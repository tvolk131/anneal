#!/usr/bin/env python3
"""Deterministic, seeded, multi-language mutation generator over pinned upstream repos.

Generates realistic, meaningful, nontrivial semantic edits across:
  - Python (exact stdlib `ast` span mutations + type annotation mutations)
  - Rust (lexer-aware token/structure mutations, skipping comments/strings/test modules)
  - C / C++ (lexer-aware token/structure mutations, skipping comments/strings/includes)
  - JavaScript / TypeScript (lexer-aware mutations + `.d.ts` declaration mutations)

Also supports curated nontrivial behavioral mutations, same-length rapid cache-stress
pairs, controlled `invalid_patch` probes, and `unsupported` lane probes.
"""

from __future__ import annotations

import ast
import hashlib
import random
import re
from dataclasses import asdict, dataclass
from pathlib import Path
from typing import Any


@dataclass(frozen=True)
class Mutant:
    id: str
    repo: str
    language: str
    path: str
    line: int
    operator: str
    category: str
    origin: str  # ast_generated | lexer_generated | curated_behavioral | curated_cache_pair | curated_invalid_patch | curated_unsupported
    description: str
    old_text: str
    new_text: str
    start_offset: int | None = None
    end_offset: int | None = None
    same_length: bool = False
    unsupported_reason: str | None = None
    cache_pair_group: str | None = None

    def to_dict(self) -> dict[str, Any]:
        return asdict(self)


def _stable_id(repo: str, path: str, line: int, operator: str, old_text: str, new_text: str) -> str:
    h = hashlib.sha256(
        f"{repo}|{path}|{line}|{operator}|{old_text}|{new_text}".encode("utf-8")
    ).hexdigest()[:10]
    return f"{repo}:{operator}:{h}"


def _line_starts(src: str) -> list[int]:
    starts = [0]
    for m in re.finditer(r"\n", src):
        starts.append(m.end())
    return starts


def _offset_for(starts: list[int], lineno: int, col_byte_offset: int, lines: list[str]) -> int:
    line_str = lines[lineno - 1]
    prefix_chars = len(line_str.encode("utf-8")[:col_byte_offset].decode("utf-8", errors="replace"))
    return starts[lineno - 1] + prefix_chars


# ---------------------------------------------------------------------------
# Per-repo target file selection (real production/library files, not vendored)
# ---------------------------------------------------------------------------

REPO_TARGET_FILES: dict[str, list[str]] = {
    "rust-shlex": ["src/lib.rs", "src/bytes.rs"],
    "rust-fnv": ["lib.rs"],
    "semver": [
        "src/eval.rs",
        "src/parse.rs",
        "src/impls.rs",
        "src/display.rs",
        "src/identifier.rs",
        "src/serde.rs",
    ],
    "cjson": ["cJSON.c", "cJSON_Utils.c"],
    "lz4": ["lib/lz4.c", "lib/lz4hc.c", "lib/lz4frame.c"],
    "xxhash": ["xxhash.h", "xxh3.h", "cli/xxhsum.c", "cli/xsum_sanity_check.c"],
    "inih": ["ini.c", "cpp/INIReader.cpp"],
    "jsmn": ["jsmn.h"],
    "sds": ["sds.c"],
    "tomli": ["src/tomli/_parser.py", "src/tomli/_re.py"],
    "jmespath": [
        "jmespath/lexer.py",
        "jmespath/parser.py",
        "jmespath/visitor.py",
        "jmespath/functions.py",
    ],
    "bottle": ["bottle.py"],
    "click": [
        "src/click/utils.py",
        "src/click/core.py",
        "src/click/types.py",
        "src/click/parser.py",
        "src/click/formatting.py",
    ],
    "trough": ["lib/index.js"],
    "zwitch": ["index.js"],
    "unified": ["lib/index.js", "lib/callable-instance.js", "index.d.ts"],
    "remark": [
        "packages/remark-parse/lib/index.js",
        "packages/remark-stringify/lib/index.js",
        "packages/remark/index.js",
        "packages/remark-cli/cli.js",
        "packages/remark/index.d.ts",
    ],
}


# ---------------------------------------------------------------------------
# 1. Python AST semantic mutator
# ---------------------------------------------------------------------------

_PY_CMP_SWAPS: dict[type[ast.cmpop], tuple[str, str, str]] = {
    ast.Lt: ("<", "<=", "cmp_boundary"),
    ast.LtE: ("<=", "<", "cmp_boundary"),
    ast.Gt: (">", ">=", "cmp_boundary"),
    ast.GtE: (">=", ">", "cmp_boundary"),
    ast.Eq: ("==", "!=", "cmp_equality"),
    ast.NotEq: ("!=", "==", "cmp_equality"),
    ast.In: ("in", "not in", "cmp_membership"),
    ast.NotIn: ("not in", "in", "cmp_membership"),
    ast.Is: ("is", "is not", "cmp_identity"),
    ast.IsNot: ("is not", "is", "cmp_identity"),
}

_PY_BINOP_SWAPS: dict[type[ast.operator], tuple[str, str]] = {
    ast.Add: ("+", "-"),
    ast.Sub: ("-", "+"),
    ast.Mult: ("*", "//"),
}


def generate_python_ast_mutants(repo: str, rel_path: str, source: str) -> list[Mutant]:
    """Generate syntactically valid, nontrivial Python AST semantic mutations."""
    try:
        tree = ast.parse(source, filename=rel_path)
    except SyntaxError:
        return []

    starts = _line_starts(source)
    lines = source.splitlines(keepends=True)
    mutants: list[Mutant] = []
    seen_spans: set[tuple[int, int, str]] = set()

    def add_span(start: int, end: int, line: int, op: str, cat: str, new_text: str, desc: str) -> None:
        if start < 0 or end <= start or end > len(source):
            return
        old_text = source[start:end]
        if old_text == new_text or "\n" in old_text and len(old_text) > 160:
            return
        key = (start, end, new_text)
        if key in seen_spans:
            return
        # Ensure resulting file still parses cleanly as valid Python.
        candidate = source[:start] + new_text + source[end:]
        try:
            ast.parse(candidate, filename=rel_path)
        except SyntaxError:
            return
        seen_spans.add(key)
        mutants.append(
            Mutant(
                id=_stable_id(repo, rel_path, line, op, old_text, new_text),
                repo=repo,
                language="python",
                path=rel_path,
                line=line,
                operator=op,
                category=cat,
                origin="ast_generated",
                description=desc,
                old_text=old_text,
                new_text=new_text,
                start_offset=start,
                end_offset=end,
                same_length=(len(old_text) == len(new_text)),
            )
        )

    # Walk only executable function/method bodies, skipping `if TYPE_CHECKING:` blocks.
    def walk_body(stmts: list[ast.stmt], in_function: bool) -> None:
        for stmt in stmts:
            if isinstance(stmt, ast.If):
                # Skip `if TYPE_CHECKING:` / `if t.TYPE_CHECKING:` static-only blocks.
                test_src = ast.get_source_segment(source, stmt.test) or ""
                if "TYPE_CHECKING" in test_src:
                    continue
                if in_function:
                    _visit_expr_in_stmt(stmt.test, stmt.lineno, is_if_test=True)
                walk_body(stmt.body, in_function)
                walk_body(stmt.orelse, in_function)
            elif isinstance(stmt, (ast.FunctionDef, ast.AsyncFunctionDef)):
                # Optional return type annotation break for typed repos (e.g. click)
                if repo == "click" and stmt.returns is not None and stmt.lineno is not None:
                    r_start = _offset_for(starts, stmt.returns.lineno, stmt.returns.col_offset, lines)
                    r_end = _offset_for(
                        starts, stmt.returns.end_lineno or stmt.returns.lineno, stmt.returns.end_col_offset or 0, lines
                    )
                    r_old = source[r_start:r_end]
                    if r_old in ("str", "bool", "None", "int"):
                        r_new = "bytes" if r_old != "bytes" else "int"
                        add_span(
                            r_start,
                            r_end,
                            stmt.returns.lineno,
                            "py_return_type_mismatch",
                            "type_annotation",
                            r_new,
                            f"Change return annotation of {stmt.name}() from `{r_old}` to `{r_new}`",
                        )
                walk_body(stmt.body, True)
            elif isinstance(stmt, ast.ClassDef):
                walk_body(stmt.body, in_function)
            elif isinstance(stmt, (ast.For, ast.AsyncFor, ast.While)):
                if in_function and isinstance(stmt, ast.While):
                    _visit_expr_in_stmt(stmt.test, stmt.lineno, is_if_test=False)
                walk_body(stmt.body, in_function)
                walk_body(stmt.orelse, in_function)
            elif isinstance(stmt, ast.Try):
                walk_body(stmt.body, in_function)
                for h in stmt.handlers:
                    walk_body(h.body, in_function)
                walk_body(stmt.orelse, in_function)
                walk_body(stmt.finalbody, in_function)
            elif isinstance(stmt, (ast.With, ast.AsyncWith)):
                walk_body(stmt.body, in_function)
            elif in_function:
                if isinstance(stmt, ast.Return) and stmt.value is not None:
                    _mutate_return(stmt)
                for sub in ast.walk(stmt):
                    if isinstance(sub, (ast.Compare, ast.BoolOp, ast.BinOp, ast.Slice)):
                        _mutate_expr(sub)

    def _visit_expr_in_stmt(expr: ast.expr, lineno: int, *, is_if_test: bool) -> None:
        if is_if_test and expr.lineno == (expr.end_lineno or expr.lineno):
            s = _offset_for(starts, expr.lineno, expr.col_offset, lines)
            e = _offset_for(starts, expr.end_lineno or expr.lineno, expr.end_col_offset or 0, lines)
            seg = source[s:e]
            if 2 <= len(seg) <= 70 and not seg.startswith("not "):
                add_span(
                    s,
                    e,
                    lineno,
                    "py_branch_invert",
                    "control_flow",
                    f"not ({seg})",
                    f"Invert branch condition `{seg}`",
                )
        for sub in ast.walk(expr):
            if isinstance(sub, (ast.Compare, ast.BoolOp, ast.BinOp, ast.Slice)):
                _mutate_expr(sub)

    def _mutate_return(stmt: ast.Return) -> None:
        val = stmt.value
        if val is None or val.lineno != (val.end_lineno or val.lineno):
            return
        s = _offset_for(starts, val.lineno, val.col_offset, lines)
        e = _offset_for(starts, val.end_lineno or val.lineno, val.end_col_offset or 0, lines)
        seg = source[s:e]
        if isinstance(val, ast.Constant) and isinstance(val.value, bool):
            rep = "False" if val.value else "True"
            add_span(s, e, stmt.lineno, "py_return_bool_flip", "return_value", rep, f"Flip return `{seg}` -> `{rep}`")
        elif isinstance(val, ast.Constant) and isinstance(val.value, int) and not isinstance(val.value, bool):
            rep = str(val.value + 1)
            add_span(s, e, stmt.lineno, "py_return_int_bump", "return_value", rep, f"Perturb return `{seg}` -> `{rep}`")
        elif isinstance(val, (ast.Dict, ast.List)) and len(seg) > 2:
            rep = "{}" if isinstance(val, ast.Dict) else "[]"
            add_span(s, e, stmt.lineno, "py_return_empty_coll", "return_value", rep, f"Empty returned collection `{seg}` -> `{rep}`")
        elif isinstance(val, (ast.Name, ast.Attribute, ast.Call)) and len(seg) <= 50 and seg != "None":
            add_span(s, e, stmt.lineno, "py_return_none", "return_value", "None", f"Return `None` instead of `{seg}`")

    def _mutate_expr(node: ast.AST) -> None:
        if isinstance(node, ast.Compare) and len(node.ops) == 1 and len(node.comparators) == 1:
            op_cls = type(node.ops[0])
            if op_cls not in _PY_CMP_SWAPS:
                return
            if node.lineno != (node.end_lineno or node.lineno):
                return
            old_op, new_op, cat = _PY_CMP_SWAPS[op_cls]
            left_end = _offset_for(
                starts, node.left.end_lineno or node.left.lineno, node.left.end_col_offset or 0, lines
            )
            right_start = _offset_for(
                starts, node.comparators[0].lineno, node.comparators[0].col_offset, lines
            )
            between = source[left_end:right_start]
            m = re.search(rf"(?<!\w){re.escape(old_op)}(?!\w)" if old_op[0].isalpha() else re.escape(old_op), between)
            if m:
                s = left_end + m.start()
                e = left_end + m.end()
                add_span(
                    s,
                    e,
                    node.lineno,
                    f"py_{cat}",
                    cat,
                    new_op,
                    f"Mutate comparison `{old_op}` -> `{new_op}`",
                )
        elif isinstance(node, ast.BoolOp) and len(node.values) == 2:
            if node.lineno != (node.end_lineno or node.lineno):
                return
            old_kw = "and" if isinstance(node.op, ast.And) else "or"
            new_kw = "or" if old_kw == "and" else "and"
            v0_end = _offset_for(
                starts, node.values[0].end_lineno or node.values[0].lineno, node.values[0].end_col_offset or 0, lines
            )
            v1_start = _offset_for(starts, node.values[1].lineno, node.values[1].col_offset, lines)
            between = source[v0_end:v1_start]
            m = re.search(rf"\b{old_kw}\b", between)
            if m:
                add_span(
                    v0_end + m.start(),
                    v0_end + m.end(),
                    node.lineno,
                    "py_bool_op",
                    "boolean_logic",
                    new_kw,
                    f"Flip boolean operator `{old_kw}` -> `{new_kw}`",
                )
        elif isinstance(node, ast.BinOp) and type(node.op) in _PY_BINOP_SWAPS:
            if node.lineno != (node.end_lineno or node.lineno):
                return
            # Avoid mutating string concatenation on literals unless integer/variable arithmetic
            if isinstance(node.left, ast.Constant) and isinstance(node.left.value, str):
                return
            if isinstance(node.right, ast.Constant) and isinstance(node.right.value, str):
                return
            old_op, new_op = _PY_BINOP_SWAPS[type(node.op)]
            l_end = _offset_for(
                starts, node.left.end_lineno or node.left.lineno, node.left.end_col_offset or 0, lines
            )
            r_start = _offset_for(starts, node.right.lineno, node.right.col_offset, lines)
            between = source[l_end:r_start]
            idx = between.find(old_op)
            if idx != -1:
                add_span(
                    l_end + idx,
                    l_end + idx + len(old_op),
                    node.lineno,
                    "py_arith_op",
                    "arithmetic",
                    new_op,
                    f"Mutate arithmetic operator `{old_op}` -> `{new_op}`",
                )
        elif isinstance(node, ast.Slice):
            if node.upper is not None and isinstance(node.upper, ast.Constant) and isinstance(node.upper.value, int):
                if node.upper.lineno == (node.upper.end_lineno or node.upper.lineno) and node.upper.value > 0:
                    s = _offset_for(starts, node.upper.lineno, node.upper.col_offset, lines)
                    e = _offset_for(
                        starts, node.upper.end_lineno or node.upper.lineno, node.upper.end_col_offset or 0, lines
                    )
                    rep = str(node.upper.value - 1)
                    add_span(
                        s,
                        e,
                        node.upper.lineno,
                        "py_slice_bound",
                        "boundary_off_by_one",
                        rep,
                        f"Shift slice upper bound `{node.upper.value}` -> `{rep}`",
                    )

    walk_body(tree.body, False)
    return mutants


# ---------------------------------------------------------------------------
# 2. Lexer-aware code mask helper for C/C++, Rust, JS/TS
# ---------------------------------------------------------------------------

def _code_segments_c_like(source: str, *, allow_backtick: bool = False, nested_block_comments: bool = False) -> list[tuple[int, int]]:
    """Return (start, end) spans of executable code outside comments and string/char literals."""
    n = len(source)
    i = 0
    seg_start = 0
    segs: list[tuple[int, int]] = []

    def flush(end: int) -> None:
        nonlocal seg_start
        if end > seg_start:
            segs.append((seg_start, end))

    while i < n:
        c = source[i]
        nxt = source[i + 1] if i + 1 < n else ""
        # Line comment
        if c == "/" and nxt == "/":
            flush(i)
            nl = source.find("\n", i + 2)
            i = n if nl == -1 else nl
            seg_start = i
            continue
        # Block comment
        if c == "/" and nxt == "*":
            flush(i)
            i += 2
            depth = 1
            while i < n and depth > 0:
                if nested_block_comments and source[i : i + 2] == "/*":
                    depth += 1
                    i += 2
                elif source[i : i + 2] == "*/":
                    depth -= 1
                    i += 2
                else:
                    i += 1
            seg_start = i
            continue
        # Double-quoted string
        if c == '"':
            flush(i)
            i += 1
            while i < n:
                if source[i] == "\\":
                    i += 2
                elif source[i] == '"':
                    i += 1
                    break
                else:
                    i += 1
            seg_start = i
            continue
        # Single-quoted string/char (in Rust, watch out for lifetimes like `'a`!)
        if c == "'":
            if not allow_backtick and nested_block_comments:
                # Rust: only treat as char literal if `'x'` or `'\...'`
                if i + 2 < n and source[i + 1] != "\\" and source[i + 2] == "'":
                    flush(i)
                    i += 3
                    seg_start = i
                    continue
                if i + 3 < n and source[i + 1] == "\\":
                    end_q = source.find("'", i + 2)
                    if end_q != -1 and end_q - i <= 10:
                        flush(i)
                        i = end_q + 1
                        seg_start = i
                        continue
                i += 1
                continue
            flush(i)
            i += 1
            while i < n:
                if source[i] == "\\":
                    i += 2
                elif source[i] == "'":
                    i += 1
                    break
                else:
                    i += 1
            seg_start = i
            continue
        # JS/TS template literal
        if allow_backtick and c == "`":
            flush(i)
            i += 1
            while i < n:
                if source[i] == "\\":
                    i += 2
                elif source[i] == "`":
                    i += 1
                    break
                else:
                    i += 1
            seg_start = i
            continue
        i += 1
    flush(n)
    return segs


def _line_of(starts: list[int], offset: int) -> int:
    lo, hi = 0, len(starts) - 1
    while lo <= hi:
        mid = (lo + hi) // 2
        if starts[mid] <= offset:
            lo = mid + 1
        else:
            hi = mid - 1
    return hi + 1


def _line_text_at(source: str, starts: list[int], lineno: int) -> str:
    s = starts[lineno - 1]
    e = starts[lineno] if lineno < len(starts) else len(source)
    return source[s:e]


# ---------------------------------------------------------------------------
# 3. Rust lexer-aware semantic mutator
# ---------------------------------------------------------------------------

def generate_rust_mutants(repo: str, rel_path: str, source: str) -> list[Mutant]:
    """Generate realistic Rust semantic mutations outside comments, strings, and #[cfg(test)]."""
    # Trim out trailing #[cfg(test)] mod ... block so mutations hit library code (not #[cfg(test)] extern crate).
    test_mod_match = re.search(r"^\s*#\[cfg\(test\)\]\s*\n\s*(?:pub\s+)?mod\b", source, re.MULTILINE)
    effective_end = test_mod_match.start() if test_mod_match else len(source)
    effective_src = source[:effective_end]

    starts = _line_starts(source)
    segs = _code_segments_c_like(effective_src, allow_backtick=False, nested_block_comments=True)
    mutants: list[Mutant] = []
    seen: set[tuple[int, int, str]] = set()

    rules: list[tuple[str, str, re.Pattern[str], Any]] = [
        ("rs_cmp_eq", "cmp_equality", re.compile(r"(?<![=!<>])==(?!=)"), lambda m: "!="),
        ("rs_cmp_ne", "cmp_equality", re.compile(r"!="), lambda m: "=="),
        ("rs_cmp_le", "cmp_boundary", re.compile(r"<="), lambda m: "<"),
        ("rs_cmp_ge", "cmp_boundary", re.compile(r">="), lambda m: ">"),
        ("rs_cmp_lt", "cmp_boundary", re.compile(r"(?<=\s)<(?=\s)"), lambda m: "<="),
        ("rs_cmp_gt", "cmp_boundary", re.compile(r"(?<=\s)>(?=\s)"), lambda m: ">="),
        ("rs_bool_and", "boolean_logic", re.compile(r"&&"), lambda m: "||"),
        ("rs_bool_or", "boolean_logic", re.compile(r"\|\|"), lambda m: "&&"),
        ("rs_bool_true", "return_value", re.compile(r"\breturn\s+true\b"), lambda m: "return false"),
        ("rs_bool_false", "return_value", re.compile(r"\breturn\s+false\b"), lambda m: "return true"),
        ("rs_arith_plus1", "boundary_off_by_one", re.compile(r"\+\s+1\b"), lambda m: "+ 2"),
        ("rs_arith_minus1", "boundary_off_by_one", re.compile(r"-\s+1\b"), lambda m: "+ 1"),
        (
            "rs_bit_shift",
            "bitwise_logic",
            re.compile(r"\.rotate_left\((\d+)\)"),
            lambda m: f".rotate_left({int(m.group(1)) + 1})",
        ),
        (
            "rs_wrapping_mul_const",
            "bitwise_logic",
            re.compile(r"wrapping_mul\((0x[0-9a-fA-F_]+)\)"),
            lambda m: f"wrapping_mul({m.group(1)} ^ 2)",
        ),
        ("rs_if_not", "control_flow", re.compile(r"\bif\s+!([a-zA-Z_][a-zA-Z0-9_.]*)"), lambda m: f"if {m.group(1)}"),
    ]

    for seg_s, seg_e in segs:
        chunk = effective_src[seg_s:seg_e]
        for op_name, cat, pat, rep_fn in rules:
            for m in pat.finditer(chunk):
                s = seg_s + m.start()
                e = seg_s + m.end()
                line = _line_of(starts, s)
                ltxt = _line_text_at(source, starts, line).strip()
                # Skip attributes, use/mod/type/struct/trait/fn signatures, match arms with `=>`
                if ltxt.startswith(("#[", "use ", "pub use ", "mod ", "struct ", "enum ", "trait ", "type ", "impl", "where ", "const ", "static ")):
                    continue
                if "=>" in ltxt and op_name in ("rs_cmp_gt", "rs_cmp_ge"):
                    continue
                old = source[s:e]
                new = rep_fn(m)
                if old == new or (s, e, new) in seen:
                    continue
                seen.add((s, e, new))
                mutants.append(
                    Mutant(
                        id=_stable_id(repo, rel_path, line, op_name, old, new),
                        repo=repo,
                        language="rust",
                        path=rel_path,
                        line=line,
                        operator=op_name,
                        category=cat,
                        origin="lexer_generated",
                        description=f"Mutate `{old}` -> `{new}` at {rel_path}:{line}",
                        old_text=old,
                        new_text=new,
                        start_offset=s,
                        end_offset=e,
                        same_length=(len(old) == len(new)),
                    )
                )
    return mutants


# ---------------------------------------------------------------------------
# 4. C / C++ lexer-aware semantic mutator
# ---------------------------------------------------------------------------

def generate_c_mutants(repo: str, rel_path: str, source: str) -> list[Mutant]:
    """Generate safe, deterministic C/C++ semantic mutations outside comments/strings/macros."""
    # For sds.c, stop before `#ifdef SDS_TEST_MAIN` so we mutate library code rather than test harness.
    test_guard = re.search(r"^\s*#\s*ifdef\s+SDS_TEST_MAIN", source, re.MULTILINE)
    effective_end = test_guard.start() if test_guard else len(source)
    effective_src = source[:effective_end]

    starts = _line_starts(source)
    segs = _code_segments_c_like(effective_src, allow_backtick=False, nested_block_comments=False)
    mutants: list[Mutant] = []
    seen: set[tuple[int, int, str]] = set()
    lang = "cpp" if rel_path.endswith((".cpp", ".cc", ".hpp")) else "c"

    # Safe operators that alter behavior without causing unbounded loops or memory corruption.
    rules: list[tuple[str, str, re.Pattern[str], Any]] = [
        ("c_cmp_eq", "cmp_equality", re.compile(r"(?<![=!<>])==(?!=)"), lambda m: "!="),
        ("c_cmp_ne", "cmp_equality", re.compile(r"!="), lambda m: "=="),
        ("c_cmp_le", "cmp_boundary", re.compile(r"<="), lambda m: "<"),
        ("c_cmp_ge", "cmp_boundary", re.compile(r">="), lambda m: ">"),
        ("c_cmp_lt", "cmp_boundary", re.compile(r"(?<=\s)<(?=\s)"), lambda m: "<="),
        ("c_cmp_gt", "cmp_boundary", re.compile(r"(?<=\s)>(?=\s)"), lambda m: ">="),
        ("c_bool_and", "boolean_logic", re.compile(r"&&"), lambda m: "||"),
        ("c_bool_or", "boolean_logic", re.compile(r"\|\|"), lambda m: "&&"),
        (
            "c_rshift_off_by_one",
            "bitwise_logic",
            re.compile(r">>\s*(\d+)\b"),
            lambda m: f">> {max(1, int(m.group(1)) - 1)}" if int(m.group(1)) > 1 else ">> 2",
        ),
        ("c_xor_assign", "bitwise_logic", re.compile(r"\^="), lambda m: "|="),
        ("c_ret_zero", "return_value", re.compile(r"\breturn\s+0\s*;"), lambda m: "return 1;"),
        ("c_ret_one", "return_value", re.compile(r"\breturn\s+1\s*;"), lambda m: "return 0;"),
        ("c_ret_neg1", "return_value", re.compile(r"\breturn\s+-1\s*;"), lambda m: "return 0;"),
        ("c_ret_true", "return_value", re.compile(r"\breturn\s+true\s*;"), lambda m: "return false;"),
        ("c_ret_false", "return_value", re.compile(r"\breturn\s+false\s*;"), lambda m: "return true;"),
    ]

    for seg_s, seg_e in segs:
        chunk = effective_src[seg_s:seg_e]
        for op_name, cat, pat, rep_fn in rules:
            for m in pat.finditer(chunk):
                s = seg_s + m.start()
                e = seg_s + m.end()
                line = _line_of(starts, s)
                ltxt = _line_text_at(source, starts, line).strip()
                # Skip preprocessor directives, loop headers (to prevent infinite loops!), malloc/free/realloc/memcpy lines (to prevent UB/OOB)
                if ltxt.startswith("#") or ltxt.endswith("\\"):
                    continue
                if re.search(r"\b(for|while|malloc|calloc|realloc|free|memcpy|memmove|memset|assert|static_assert|typedef|template)\b", ltxt):
                    continue
                # Avoid mutating NULL-pointer safety guards to prevent UB/segfaults
                if "NULL" in ltxt:
                    continue
                # Avoid mutating `->` or C++ `std::` templates
                if "->" in ltxt and op_name in ("c_cmp_gt", "c_cmp_lt"):
                    continue
                old = source[s:e]
                new = rep_fn(m)
                if old == new or (s, e, new) in seen:
                    continue
                seen.add((s, e, new))
                mutants.append(
                    Mutant(
                        id=_stable_id(repo, rel_path, line, op_name, old, new),
                        repo=repo,
                        language=lang,
                        path=rel_path,
                        line=line,
                        operator=op_name,
                        category=cat,
                        origin="lexer_generated",
                        description=f"Mutate `{old}` -> `{new}` at {rel_path}:{line}",
                        old_text=old,
                        new_text=new,
                        start_offset=s,
                        end_offset=e,
                        same_length=(len(old) == len(new)),
                    )
                )
    return mutants


# ---------------------------------------------------------------------------
# 5. JavaScript / TypeScript lexer-aware semantic mutator
# ---------------------------------------------------------------------------

def generate_js_ts_mutants(repo: str, rel_path: str, source: str) -> list[Mutant]:
    """Generate realistic JS/TS semantic mutations and `.d.ts` type-declaration mutations."""
    starts = _line_starts(source)
    segs = _code_segments_c_like(source, allow_backtick=True, nested_block_comments=False)
    mutants: list[Mutant] = []
    seen: set[tuple[int, int, str]] = set()

    if rel_path.endswith(".d.ts"):
        # TypeScript declaration mutations: alter exported return/property types to test `tsc`.
        dts_rules: list[tuple[str, re.Pattern[str], Any]] = [
            ("ts_dts_ret_str", re.compile(r"\):\s*string\b"), lambda m: "): number"),
            ("ts_dts_ret_bool", re.compile(r"\):\s*boolean\b"), lambda m: "): number"),
            ("ts_dts_ret_void", re.compile(r"\):\s*void\b"), lambda m: "): number"),
            ("ts_dts_ret_this", re.compile(r"\):\s*this\b"), lambda m: "): number"),
            ("ts_dts_prop_bool", re.compile(r":\s*boolean\s*;"), lambda m: ": number;"),
            ("ts_dts_export_type", re.compile(r"\bexport\s+type\s+(\w+)\s*="), lambda m: f"export type {m.group(1)}_BROKEN ="),
        ]
        for seg_s, seg_e in segs:
            chunk = source[seg_s:seg_e]
            for op_name, pat, rep_fn in dts_rules:
                for m in pat.finditer(chunk):
                    s = seg_s + m.start()
                    e = seg_s + m.end()
                    line = _line_of(starts, s)
                    old = source[s:e]
                    new = rep_fn(m)
                    if old == new or (s, e, new) in seen:
                        continue
                    seen.add((s, e, new))
                    mutants.append(
                        Mutant(
                            id=_stable_id(repo, rel_path, line, op_name, old, new),
                            repo=repo,
                            language="typescript",
                            path=rel_path,
                            line=line,
                            operator=op_name,
                            category="type_declaration",
                            origin="lexer_generated",
                            description=f"Mutate TS declaration `{old}` -> `{new}` at {rel_path}:{line}",
                            old_text=old,
                            new_text=new,
                            start_offset=s,
                            end_offset=e,
                            same_length=(len(old) == len(new)),
                        )
                    )
        return mutants

    lang = "typescript" if repo in ("unified", "remark") else "javascript"
    js_rules: list[tuple[str, str, re.Pattern[str], Any]] = [
        ("js_strict_eq", "cmp_equality", re.compile(r"==="), lambda m: "!=="),
        ("js_strict_ne", "cmp_equality", re.compile(r"!=="), lambda m: "==="),
        ("js_cmp_le", "cmp_boundary", re.compile(r"<="), lambda m: "<"),
        ("js_cmp_ge", "cmp_boundary", re.compile(r">="), lambda m: ">"),
        ("js_cmp_lt", "cmp_boundary", re.compile(r"(?<=\s)<(?=\s)"), lambda m: "<="),
        ("js_cmp_gt", "cmp_boundary", re.compile(r"(?<=\s)>(?=\s)"), lambda m: ">="),
        ("js_bool_and", "boolean_logic", re.compile(r"&&"), lambda m: "||"),
        ("js_bool_or", "boolean_logic", re.compile(r"\|\|"), lambda m: "&&"),
        ("js_ret_true", "return_value", re.compile(r"\breturn\s+true\b"), lambda m: "return false"),
        ("js_ret_false", "return_value", re.compile(r"\breturn\s+false\b"), lambda m: "return true"),
        ("js_arith_plus1", "boundary_off_by_one", re.compile(r"\+\s+1\b"), lambda m: "+ 2"),
        ("js_arith_minus1", "boundary_off_by_one", re.compile(r"-\s+1\b"), lambda m: "+ 1"),
        ("js_if_not", "control_flow", re.compile(r"\bif\s*\(\s*!([a-zA-Z_$][\w$.]*)\s*\)"), lambda m: f"if ({m.group(1)})"),
    ]

    for seg_s, seg_e in segs:
        chunk = source[seg_s:seg_e]
        for op_name, cat, pat, rep_fn in js_rules:
            for m in pat.finditer(chunk):
                s = seg_s + m.start()
                e = seg_s + m.end()
                line = _line_of(starts, s)
                ltxt = _line_text_at(source, starts, line).strip()
                if ltxt.startswith(("import ", "export ", "/**", "*", "//")):
                    continue
                # Avoid mutating loop termination conditions (`while (++index < ...)`) to prevent hangs
                if re.search(r"\b(while|for)\s*\(", ltxt):
                    continue
                if "=>" in ltxt and op_name in ("js_cmp_gt", "js_cmp_ge"):
                    continue
                old = source[s:e]
                new = rep_fn(m)
                if old == new or (s, e, new) in seen:
                    continue
                seen.add((s, e, new))
                mutants.append(
                    Mutant(
                        id=_stable_id(repo, rel_path, line, op_name, old, new),
                        repo=repo,
                        language=lang,
                        path=rel_path,
                        line=line,
                        operator=op_name,
                        category=cat,
                        origin="lexer_generated",
                        description=f"Mutate `{old}` -> `{new}` at {rel_path}:{line}",
                        old_text=old,
                        new_text=new,
                        start_offset=s,
                        end_offset=e,
                        same_length=(len(old) == len(new)),
                    )
                )
    return mutants


# ---------------------------------------------------------------------------
# 6. Curated nontrivial behavioral, coverage-gap, cache-pair, invalid, unsupported
# ---------------------------------------------------------------------------

def generate_curated_mutants(repo: str, checkout_dir: Path) -> list[Mutant]:
    """Build curated nontrivial behavioral mutations, cache-stress pairs, invalid patches, and unsupported probes."""
    out: list[Mutant] = []

    def add_replace(
        rel_path: str,
        op: str,
        cat: str,
        origin: str,
        old: str,
        new: str,
        desc: str,
        *,
        lang: str,
        unsupported_reason: str | None = None,
        cache_pair_group: str | None = None,
    ) -> None:
        fp = checkout_dir / rel_path
        line = 1
        start_off: int | None = None
        end_off: int | None = None
        if fp.is_file():
            text = fp.read_text(encoding="utf-8", errors="replace")
            idx = text.find(old)
            if idx != -1:
                starts = _line_starts(text)
                line = _line_of(starts, idx)
                start_off = idx
                end_off = idx + len(old)
        out.append(
            Mutant(
                id=_stable_id(repo, rel_path, line, op, old, new),
                repo=repo,
                language=lang,
                path=rel_path,
                line=line,
                operator=op,
                category=cat,
                origin=origin,
                description=desc,
                old_text=old,
                new_text=new,
                start_offset=start_off,
                end_offset=end_off,
                same_length=(len(old) == len(new)),
                unsupported_reason=unsupported_reason,
                cache_pair_group=cache_pair_group,
            )
        )

    if repo == "semver":
        # Feature-gated edits in src/serde.rs:
        # 1) Type break behind #[cfg(feature = "serde")] -> caught by native `cargo test --features serde` (genuine coverage false green before overlay)
        # 2) Valid-Rust semantic edit -> tests whether upstream `cargo test --features serde` actually asserts serialized Version output
        add_replace(
            "src/serde.rs",
            "curated_serde_feature_type_break",
            "feature_gated_type_error",
            "curated_behavioral",
            "serializer.collect_str(self)",
            "serializer.collect_str(12345u32 + \"bad\")",
            "Type mismatch inside Serialize for Version behind #[cfg(feature = \"serde\")]",
            lang="rust",
        )
        add_replace(
            "src/serde.rs",
            "curated_serde_req_serialize_break",
            "feature_gated_behavior",
            "curated_behavioral",
            "impl Serialize for VersionReq {\n    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>\n    where\n        S: Serializer,\n    {\n        serializer.collect_str(self)",
            'impl Serialize for VersionReq {\n    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>\n    where\n        S: Serializer,\n    {\n        serializer.collect_str("*")',
            "Serialize every VersionReq as wildcard '*' behind #[cfg(feature = \"serde\")]",
            lang="rust",
        )
        # Unsupported fuzz lane probe
        add_replace(
            "fuzz/parse_version.rs",
            "curated_unsupported_fuzz",
            "unsupported_lane",
            "curated_unsupported",
            "assert_eq!(v1, v2);",
            "assert_ne!(v1, v2);",
            "Mutate nightly cargo-fuzz target fuzz/parse_version.rs (requires libfuzzer-sys)",
            lang="rust",
            unsupported_reason="Requires nightly Rust + cargo-fuzz + libfuzzer-sys (unavailable offline)",
        )
        # Same-length rapid cache-stress pair on src/eval.rs
        add_replace(
            "src/eval.rs",
            "curated_cache_pair_a",
            "cache_stress",
            "curated_cache_pair",
            "return ver.major > cmp.major;",
            "return ver.major < cmp.major;",
            "Same-length cache-stress pair A: invert major version > to <",
            lang="rust",
            cache_pair_group="semver_eval_major",
        )
        add_replace(
            "src/eval.rs",
            "curated_cache_pair_b",
            "cache_stress",
            "curated_cache_pair",
            "return ver.minor > minor;",
            "return ver.minor < minor;",
            "Same-length cache-stress pair B: invert minor version > to <",
            lang="rust",
            cache_pair_group="semver_eval_major",
        )

    elif repo == "rust-shlex":
        add_replace(
            "fuzz/fuzz_targets/fuzz_next.rs",
            "curated_unsupported_fuzz",
            "unsupported_lane",
            "curated_unsupported",
            "while let Some(_word) = sh.next() {}",
            "while let Some(_word) = sh.next() { break; }",
            "Mutate nightly cargo-fuzz target fuzz/fuzz_targets/fuzz_next.rs",
            lang="rust",
            unsupported_reason="Requires nightly Rust + cargo-fuzz + libfuzzer-sys (unavailable offline)",
        )
        add_replace(
            "src/lib.rs",
            "curated_invalid_missing_anchor",
            "invalid_patch",
            "curated_invalid_patch",
            "THIS_ANCHOR_DOES_NOT_EXIST_IN_SHLEX",
            "REPLACEMENT",
            "Controlled invalid patch probe: missing source anchor",
            lang="rust",
        )

    elif repo == "cjson":
        # Nontrivial behavioral mutations in cJSON_Utils.c (JSON Pointer / Patch) — unmodeled in corpus BUILD!
        add_replace(
            "cJSON_Utils.c",
            "curated_cjson_utils_case_cmp",
            "unmodeled_library_unit",
            "curated_behavioral",
            "return tolower(*string1) - tolower(*string2);",
            "return 0;",
            "Force cJSON_Utils compare_strings to always return equal (breaks JSON Pointer/Patch lookup)",
            lang="c",
        )
        # Nontrivial behavioral mutations in cJSON.c exercised by unmodeled Unity suites (parse_hex4, cjson_add, print_array)
        add_replace(
            "cJSON.c",
            "curated_cjson_hex4_shift",
            "unmodeled_test_suite",
            "curated_behavioral",
            "h += (unsigned int) 10 + input[i] - 'A';",
            "h += (unsigned int) 11 + input[i] - 'A';",
            "Off-by-one uppercase hex nibble decoding in cJSON.c parse_hex4",
            lang="c",
        )
        # Same-length cache-stress pair in cJSON.c
        add_replace(
            "cJSON.c",
            "curated_cache_pair_a",
            "cache_stress",
            "curated_cache_pair",
            "item->valuedouble = number;",
            "item->valuedouble = -number;",
            "Cache-stress pair A: negate parsed valuedouble",
            lang="c",
            cache_pair_group="cjson_number",
        )

    elif repo == "lz4":
        # Nontrivial mutations in lib/lz4frame.c and lib/lz4hc.c (unmodeled by default corpus BUILD!)
        add_replace(
            "lib/lz4frame.c",
            "curated_lz4frame_magic_corrupt",
            "unmodeled_frame_api",
            "curated_behavioral",
            "LZ4F_writeLE32(dstPtr, LZ4F_MAGICNUMBER);",
            "LZ4F_writeLE32(dstPtr, LZ4F_MAGICNUMBER ^ 1U);",
            "Corrupt LZ4 frame magic header in lib/lz4frame.c",
            lang="c",
        )
        add_replace(
            "lib/lz4hc.c",
            "curated_lz4hc_level_clamp",
            "unmodeled_hc_api",
            "curated_behavioral",
            "return LZ4HC_compress_generic(&ctx->internal_donotuse, source, dest, sourceSizePtr, targetDestSize, cLevel, fillOutput);",
            "return 0;",
            "Disable LZ4HC_compress_generic output in lib/lz4hc.c",
            lang="c",
        )
        add_replace(
            "tests/frametest.c",
            "curated_lz4_frametest_break",
            "unmodeled_test_harness",
            "curated_behavioral",
            "int main(int argc, const char** argv)",
            "int main(int argc, const char** argv) { return 1; }",
            "Force upstream tests/frametest.c main() to fail immediately",
            lang="c",
        )

    elif repo == "xxhash":
        # Mutations in collisions harness (unmodeled by 4 empty-input CLI checks!)
        add_replace(
            "tests/collisions/main.c",
            "curated_xxhash_collisions_break",
            "unmodeled_test_harness",
            "curated_behavioral",
            "int main(int argc, const char** argv)",
            "int main(int argc, const char** argv) { return 1; }",
            "Break upstream tests/collisions/main.c entry point",
            lang="c",
        )

    elif repo == "inih":
        # Unmodeled C++ wrapper cpp/INIReader.cpp
        add_replace(
            "cpp/INIReader.cpp",
            "curated_inih_cpp_getint_break",
            "unmodeled_cpp_wrapper",
            "curated_behavioral",
            "return end > value ? n : default_value;",
            "return default_value;",
            "Always return default_value in cpp/INIReader.cpp::GetInteger",
            lang="cpp",
        )
        add_replace(
            "cpp/INIReader.cpp",
            "curated_inih_cpp_getbool_break",
            "unmodeled_cpp_wrapper",
            "curated_behavioral",
            'if (valstr == "true" || valstr == "yes" || valstr == "on" || valstr == "1")',
            'if (valstr == "NEVER_TRUE")',
            "Break truthy string parsing in cpp/INIReader.cpp::GetBoolean",
            lang="cpp",
        )

    elif repo == "tomli":
        # TOML spec behavior tested by tests/test_data.py (900+ toml-test fixtures) but skipped by corpus BUILD!
        add_replace(
            "src/tomli/_re.py",
            "curated_tomli_datetime_offset_sign",
            "unmodeled_spec_suite",
            "curated_behavioral",
            'sign = 1 if sign_str == "+" else -1',
            'sign = -1 if sign_str == "+" else 1',
            "Invert timezone offset sign (+/-) in src/tomli/_re.py::cached_tz",
            lang="python",
        )
        add_replace(
            "src/tomli/_re.py",
            "curated_tomli_microsecond_pad",
            "unmodeled_spec_suite",
            "curated_behavioral",
            'micros = int(micros_str.ljust(6, "0"))',
            'micros = int(micros_str.rjust(6, "0"))',
            "Right-justify instead of left-justify fractional seconds in src/tomli/_re.py",
            lang="python",
        )
        # Controlled invalid patch probe: no-op identical edit
        add_replace(
            "src/tomli/_parser.py",
            "curated_invalid_noop",
            "invalid_patch",
            "curated_invalid_patch",
            "return out.data.dict",
            "return out.data.dict",
            "Controlled invalid patch probe: empty no-op replacement",
            lang="python",
        )

    elif repo == "jmespath":
        # Compliance-suite-sensitive behavior in jmespath/functions.py & visitor.py
        add_replace(
            "jmespath/functions.py",
            "curated_jmespath_sort_reverse",
            "compliance_behavior",
            "curated_behavioral",
            "return list(reversed(arg))",
            "return list(arg)",
            "Disable reverse() function reversal in jmespath/functions.py",
            lang="python",
        )
        add_replace(
            "jmespath/functions.py",
            "curated_jmespath_ceil_floor",
            "compliance_behavior",
            "curated_behavioral",
            "return math.ceil(arg)",
            "return math.floor(arg)",
            "Swap ceil() to floor() in jmespath/functions.py",
            lang="python",
        )

    elif repo == "bottle":
        # Controlled invalid patch probe: nonexistent file path
        add_replace(
            "does/not/exist.py",
            "curated_invalid_missing_file",
            "invalid_patch",
            "curated_invalid_patch",
            "foo",
            "bar",
            "Controlled invalid patch probe: nonexistent target path",
            lang="python",
        )
        # Same-length cache-stress pair in bottle.py
        add_replace(
            "bottle.py",
            "curated_cache_pair_a",
            "cache_stress",
            "curated_cache_pair",
            "return string.replace('&', '&amp;').replace('<', '&lt;').replace('>', '&gt;')",
            "return string.replace('&', '&amp;').replace('<', '&gt;').replace('>', '&lt;')",
            "Same-length cache-stress pair A: swap < and > entities in html_escape",
            lang="python",
            cache_pair_group="bottle_escape",
        )
        add_replace(
            "bottle.py",
            "curated_cache_pair_b",
            "cache_stress",
            "curated_cache_pair",
            "return string.replace('&', '&amp;').replace('<', '&lt;').replace('>', '&gt;')",
            "return string.replace('&', '&lt;').replace('<', '&amp;').replace('>', '&gt;')",
            "Same-length cache-stress pair B: swap & and < entities in html_escape",
            lang="python",
            cache_pair_group="bottle_escape",
        )

    elif repo == "click":
        add_replace(
            "src/click/utils.py",
            "curated_click_short_help",
            "runtime_behavior",
            "curated_behavioral",
            "help = help[:paragraph_end]",
            "help = help[paragraph_end:]",
            "Slice after paragraph_end instead of before in make_default_short_help",
            lang="python",
        )
        add_replace(
            "src/click/utils.py",
            "curated_click_mypy_only",
            "type_annotation",
            "curated_behavioral",
            "def make_str(value: t.Any) -> str:",
            "def make_str(value: t.Any) -> int:",
            "Type-only break in make_str() return annotation (caught by mypy while pytest passes)",
            lang="python",
        )

    elif repo == "unified":
        add_replace(
            "lib/index.js",
            "curated_unified_parse_empty",
            "runtime_behavior",
            "curated_behavioral",
            "return parser(String(realFile), realFile)",
            "return parser('', realFile)",
            "Pass empty string to parser in unified lib/index.js",
            lang="typescript",
        )

    elif repo == "remark":
        add_replace(
            "packages/remark-stringify/lib/index.js",
            "curated_remark_cross_pkg_stringify",
            "cross_package_behavior",
            "curated_behavioral",
            "return toMarkdown(tree, {",
            "return 'MUT:' + toMarkdown(tree, {",
            "Prepend prefix in remark-stringify cross-package dependency",
            lang="typescript",
        )
        add_replace(
            "packages/remark-parse/lib/index.js",
            "curated_remark_cross_pkg_parse",
            "cross_package_behavior",
            "curated_behavioral",
            "return fromMarkdown(document, {",
            "return fromMarkdown('', {",
            "Ignore input document in remark-parse cross-package dependency",
            lang="typescript",
        )

    return out


# ---------------------------------------------------------------------------
# Public catalog generation, seeded selection, sampling, and sharding
# ---------------------------------------------------------------------------

def enumerate_repo_mutants(repo: str, checkout_dir: Path) -> list[Mutant]:
    """Deterministically enumerate all candidate mutants for one adopted checkout."""
    candidates: list[Mutant] = []
    # Curated mutants first (deterministic order)
    candidates.extend(generate_curated_mutants(repo, checkout_dir))

    # Automated AST / lexer mutants across target production files
    for rel_path in REPO_TARGET_FILES.get(repo, []):
        fp = checkout_dir / rel_path
        if not fp.is_file():
            continue
        source = fp.read_text(encoding="utf-8", errors="replace")
        if rel_path.endswith(".py"):
            candidates.extend(generate_python_ast_mutants(repo, rel_path, source))
        elif rel_path.endswith(".rs"):
            candidates.extend(generate_rust_mutants(repo, rel_path, source))
        elif rel_path.endswith((".c", ".h", ".cpp", ".cc", ".hpp")):
            candidates.extend(generate_c_mutants(repo, rel_path, source))
        elif rel_path.endswith((".js", ".mjs", ".ts", ".d.ts")):
            candidates.extend(generate_js_ts_mutants(repo, rel_path, source))

    # Deduplicate by stable ID while preserving deterministic canonical sort
    by_id: dict[str, Mutant] = {}
    for m in candidates:
        by_id.setdefault(m.id, m)
    return sorted(by_id.values(), key=lambda m: (m.repo, m.origin != "curated_behavioral", m.path, m.line, m.id))


def select_repo_mutants(
    candidates: list[Mutant],
    *,
    per_repo: int,
    seed: int,
    include_curated: bool = True,
) -> list[Mutant]:
    """Deterministically select up to `per_repo` diverse mutants using `seed`.

    Balances across curated probes, files, and operator categories so no single
    file or operator dominates a repo's sample.
    """
    if per_repo <= 0 or not candidates:
        return []

    curated = [m for m in candidates if m.origin.startswith("curated_")] if include_curated else []
    generated = [m for m in candidates if not m.origin.startswith("curated_")]

    selected: list[Mutant] = []
    # Always include curated probes (up to half of per_repo, or all if per_repo allows)
    selected.extend(curated[: max(len(curated), 0) if len(curated) <= per_repo else per_repo])
    remaining = per_repo - len(selected)
    if remaining <= 0 or not generated:
        return selected[:per_repo]

    # Group generated mutants by (path, category) and round-robin with seeded shuffle inside each bucket
    rng = random.Random(f"{seed}:{candidates[0].repo}")
    buckets: dict[tuple[str, str], list[Mutant]] = {}
    for m in generated:
        buckets.setdefault((m.path, m.category), []).append(m)
    bucket_keys = sorted(buckets.keys())
    rng.shuffle(bucket_keys)
    for k in bucket_keys:
        rng.shuffle(buckets[k])

    idx = 0
    while len(selected) < per_repo:
        progressed = False
        for k in bucket_keys:
            if idx < len(buckets[k]):
                selected.append(buckets[k][idx])
                progressed = True
                if len(selected) >= per_repo:
                    break
        if not progressed:
            break
        idx += 1

    # Keep cache-stress pairs adjacent so rapid sequential execution directly tests cache invalidation
    pairs = [m for m in selected if m.cache_pair_group]
    others = [m for m in selected if not m.cache_pair_group]
    pairs.sort(key=lambda m: (m.cache_pair_group or "", m.operator))
    return others + pairs


def apply_global_sample_and_shard(
    mutants: list[Mutant],
    *,
    seed: int,
    sample: int | None = None,
    shard: tuple[int, int] | None = None,
) -> list[Mutant]:
    """Apply optional global seeded sampling and exact disjoint K/N sharding."""
    items = list(mutants)
    if sample is not None and sample < len(items):
        rng = random.Random(f"global-sample:{seed}")
        chosen_idx = sorted(rng.sample(range(len(items)), sample))
        items = [items[i] for i in chosen_idx]
    if shard is not None:
        k, n = shard
        if n < 1 or k < 1 or k > n:
            raise ValueError(f"Invalid shard {k}/{n}: require 1 <= K <= N")
        items = [m for i, m in enumerate(items) if (i % n) == (k - 1)]
    return items


def apply_mutant(checkout_dir: Path, mutant: Mutant) -> tuple[bool, bytes | None, str | None]:
    """Apply a mutant to `checkout_dir`. Returns (applied_ok, original_bytes, error_reason)."""
    target = (checkout_dir / mutant.path).resolve()
    root_res = checkout_dir.resolve()
    if root_res not in target.parents:
        return False, None, f"path_escapes_checkout:{mutant.path}"
    if not target.is_file():
        return False, None, f"missing_target_file:{mutant.path}"
    if mutant.old_text == mutant.new_text:
        return False, None, "empty_noop_patch"

    orig_bytes = target.read_bytes()
    text = orig_bytes.decode("utf-8", errors="replace")

    if mutant.start_offset is not None and mutant.end_offset is not None:
        s, e = mutant.start_offset, mutant.end_offset
        if 0 <= s < e <= len(text) and text[s:e] == mutant.old_text:
            updated = text[:s] + mutant.new_text + text[e:]
            if updated == text:
                return False, orig_bytes, "empty_noop_patch"
            target.write_text(updated, encoding="utf-8")
            return True, orig_bytes, None

    if mutant.old_text not in text:
        return False, orig_bytes, "anchor_not_found"
    updated = text.replace(mutant.old_text, mutant.new_text, 1)
    if updated == text:
        return False, orig_bytes, "empty_noop_patch"
    target.write_text(updated, encoding="utf-8")
    return True, orig_bytes, None
