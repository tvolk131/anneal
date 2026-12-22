#!/usr/bin/env python3
"""Consumer-owned backward compatibility probes for Anneal test macros.

One standard-library engine backs every kit in `compat.bzl`. Each kit compares
exactly two inputs, `previous` and `current`, plus optional consumer-owned
probes (recorded payloads, recorded requests, CLI cases). Producers never list
their consumers.

Kits:

  openapi     OpenAPI 3.0/3.1 JSON: operations, parameters, bodies, responses,
              plus optional in-process WSGI replay of recorded old-client
              requests against the previous and the current app.
  jsonschema  JSON Schema subset: generated witness instances and recorded
              samples cross-validated between the two versions.
  cli         Runs recorded invocations against the previous and the current
              executable and compares exit codes and stdout.
  protobuf    FileDescriptorSet diff plus cross-version wire round trips
              through the official Python protobuf runtime.

Exit codes are part of the contract:

  0  compatible (or, with --expect, broken for exactly the expected causes)
  1  incompatible (or an --expect / --accept rule did not match)
  2  unsupported input or invalid probe: fail closed, never a pass

Output is TAP version 13. Each finding carries a stable `code` and `where` in
its YAML block so Anneal reports structured diagnostics. `--report FILE`
writes the full JSON report.
"""
import argparse
import fnmatch
import importlib.machinery
import importlib.util
import io
import json
import math
import os
import re
import stat
import subprocess
import sys
import tempfile

KIT_VERSION = "1"
EXIT_OK, EXIT_BREAK, EXIT_UNSUPPORTED = 0, 1, 2
_MISSING = object()


# --------------------------------------------------------------------------
# Findings, outcome and output
# --------------------------------------------------------------------------


class Unsupported(Exception):
    """Input outside the supported subset. Always fails closed."""

    def __init__(self, code, where, message):
        super().__init__(message)
        self.code = code
        self.where = where
        self.message = message


def preview(value, limit=160):
    try:
        text = json.dumps(value, sort_keys=True, ensure_ascii=True)
    except (TypeError, ValueError):
        text = repr(value)
    return text if len(text) <= limit else text[: limit - 3] + "..."


class Report:
    def __init__(self, kit):
        self.kit = kit
        self.items = []
        self._seen = set()
        self.stats = {}

    def add(self, severity, code, where, message, witness=_MISSING):
        full = code if code.startswith(self.kit + ".") or code.startswith("compat.") else self.kit + "." + code
        key = (severity, full, where)
        if key in self._seen:
            return
        self._seen.add(key)
        item = {"severity": severity, "code": full, "where": where, "message": message}
        if witness is not _MISSING:
            item["witness"] = witness
        self.items.append(item)

    def brk(self, code, where, message, witness=_MISSING):
        self.add("break", code, where, message, witness)

    def warn(self, code, where, message):
        self.add("warning", code, where, message)

    def unsupported(self, code, where, message):
        self.add("unsupported", code, where, message)

    def count(self, key, n=1):
        self.stats[key] = self.stats.get(key, 0) + n


def parse_rule(text):
    code, sep, where = text.partition("@")
    code = code.strip()
    if not code:
        raise SystemExit("compat: empty rule {!r}".format(text))
    return code, (where.strip() if sep else None)


def rule_matches(rule, kit, item):
    code, where = rule
    codes = [code] if code.startswith(kit + ".") or code.startswith("compat.") else [code, kit + "." + code]
    if not any(fnmatch.fnmatchcase(item["code"], c) for c in codes):
        return False
    return where is None or fnmatch.fnmatchcase(item["where"], where)


def finish(report, expect, accept, report_path=None, out=None):
    """Apply accept/expect rules, print TAP, return the exit code."""
    out = out or sys.stdout
    kit = report.kit
    accept_rules = [parse_rule(r) for r in accept]
    expect_rules = [parse_rule(r) for r in expect]
    for rule, text in zip(accept_rules, accept):
        hit = False
        for item in report.items:
            if item["severity"] == "break" and rule_matches(rule, kit, item):
                item["severity"] = "accepted"
                item["accepted_by"] = text
                hit = True
        if not hit:
            report.brk("compat.stale_accept", text, "accept rule matches no current break; remove it")
    breaks = [i for i in report.items if i["severity"] == "break"]
    unsupported = [i for i in report.items if i["severity"] == "unsupported"]
    meta = []
    if unsupported:
        status, code = "unsupported", EXIT_UNSUPPORTED
    elif expect_rules:
        unmatched = [t for r, t in zip(expect_rules, expect) if not any(rule_matches(r, kit, b) for b in breaks)]
        unexpected = [b for b in breaks if not any(rule_matches(r, kit, b) for r in expect_rules)]
        for b in breaks:
            if b not in unexpected:
                b["severity"] = "expected"
        for text in unmatched:
            meta.append({"severity": "break", "code": "compat.expected_break_missing", "where": text,
                         "message": "expected break did not occur; the versions no longer differ for this cause"})
        for b in unexpected:
            b["message"] = "unexpected cause (not in expect_break): " + b["message"]
        if not breaks:
            status, code = "unexpectedly_compatible", EXIT_BREAK
        elif unmatched or unexpected:
            status, code = "wrong_cause", EXIT_BREAK
        else:
            status, code = "expected_break", EXIT_OK
    elif breaks:
        status, code = "incompatible", EXIT_BREAK
    else:
        status, code = "compatible", EXIT_OK
    items = report.items + meta
    write_tap(kit, items, status, out)
    counts = {}
    for i in items:
        counts[i["severity"]] = counts.get(i["severity"], 0) + 1
    summary = ", ".join("{} {}".format(v, k) for k, v in sorted(counts.items())) or "no findings"
    out.write("# compat {}: {} ({}); exit {}\n".format(kit, status, summary, code))
    if report_path:
        with open(report_path, "w") as fh:
            json.dump({"kit": kit, "kit_version": KIT_VERSION, "status": status, "exit": code,
                       "stats": report.stats, "findings": items}, fh, indent=2, sort_keys=True)
            fh.write("\n")
    return code


def yaml_quote(text, prose=False):
    """Single-quoted YAML. Prose swaps apostrophes for backticks: TAP consumers
    such as Anneal strip the quotes without unescaping. --report keeps exact text."""
    text = str(text).replace("\n", " ")
    text = text.replace("'", "`") if prose else text.replace("'", "''")
    return "'" + text + "'"


def write_tap(kit, items, status, out):
    order = {"unsupported": 0, "break": 1, "expected": 2, "accepted": 3, "warning": 4}
    items = sorted(items, key=lambda i: (order.get(i["severity"], 9), i["code"], i["where"]))
    out.write("TAP version 13\n")
    out.write("1..{}\n".format(max(1, len(items))))
    if not items:
        out.write("ok 1 - {} compatible\n".format(kit))
        return
    for n, item in enumerate(items, 1):
        label = "{} {}".format(item["code"], item["where"]).replace("#", "%23")
        failing = item["severity"] in ("break", "unsupported")
        if failing:
            out.write("not ok {} - {}\n".format(n, label))
            out.write("  ---\n")
            out.write("  code: {}\n".format(yaml_quote(item["code"])))
            out.write("  where: {}\n".format(yaml_quote(item["where"])))
            out.write("  error: {}\n".format(yaml_quote(item["message"], prose=True)))
            if "witness" in item:
                out.write("  witness: {}\n".format(yaml_quote(preview(item["witness"]), prose=True)))
            out.write("  ...\n")
        else:
            directive = {"expected": "expected break", "accepted": "accepted", "warning": "warning"}.get(
                item["severity"], item["severity"])
            out.write("ok {} - {} # {}: {}\n".format(n, label, directive, item["message"].replace("#", "%23")))


# --------------------------------------------------------------------------
# JSON Schema subset: resolution, audit, validation, witnesses
# --------------------------------------------------------------------------

ANNOTATIONS = {
    "title", "description", "default", "examples", "example", "deprecated", "readOnly",
    "writeOnly", "$comment", "$schema", "$id", "externalDocs", "xml", "discriminator",
    "contentMediaType", "contentEncoding", "$defs", "definitions",
}
VALIDATION = {
    "type", "enum", "const", "properties", "required", "additionalProperties", "items",
    "minItems", "maxItems", "uniqueItems", "minimum", "maximum", "exclusiveMinimum",
    "exclusiveMaximum", "multipleOf", "minLength", "maxLength", "pattern", "format",
    "nullable", "anyOf", "oneOf", "allOf", "$ref", "minProperties", "maxProperties",
}
SUPPORTED_DIALECTS = {
    None, "http://json-schema.org/draft-04/schema#", "http://json-schema.org/draft-06/schema#",
    "http://json-schema.org/draft-07/schema#", "https://json-schema.org/draft/2019-09/schema",
    "https://json-schema.org/draft/2020-12/schema", "http://json-schema.org/draft-07/schema",
    "http://json-schema.org/draft-04/schema", "http://json-schema.org/draft-06/schema",
}
JSON_TYPES = ("null", "boolean", "integer", "number", "string", "array", "object")
FORMAT_SAMPLES = {
    "date-time": "2026-01-02T03:04:05Z", "date": "2026-01-02", "time": "03:04:05Z",
    "email": "compat@example.com", "uuid": "00000000-0000-4000-8000-000000000001",
    "uri": "https://example.com/compat", "uri-reference": "/compat", "hostname": "example.com",
    "ipv4": "192.0.2.1", "ipv6": "2001:db8::1", "byte": "Y29tcGF0", "binary": "compat",
    "password": "compat-secret", "duration": "P1D",
}
MAX_WITNESSES = 512
MAX_DEPTH = 6


def ptr_unescape(token):
    return token.replace("~1", "/").replace("~0", "~")


class SchemaDoc:
    """One JSON document holding schemas, with local `$ref` resolution."""

    def __init__(self, root, label):
        self.root = root
        self.label = label
        self._audited = set()

    def lookup(self, ref):
        if not isinstance(ref, str) or not ref.startswith("#"):
            raise Unsupported("unsupported_ref", str(ref), "only local '#/...' references are supported")
        node = self.root
        frag = ref[1:]
        if frag and not frag.startswith("/"):
            raise Unsupported("unsupported_ref", ref, "anchor references are not supported")
        for token in [ptr_unescape(t) for t in frag.split("/")[1:]]:
            if isinstance(node, list) and token.isdigit() and int(token) < len(node):
                node = node[int(token)]
            elif isinstance(node, dict) and token in node:
                node = node[token]
            else:
                raise Unsupported("unresolved_ref", ref, "{} does not resolve in {}".format(ref, self.label))
        return node

    def resolve(self, schema):
        seen = []
        while isinstance(schema, dict) and "$ref" in schema:
            ref = schema["$ref"]
            if ref in seen:
                raise Unsupported("ref_cycle", ref, "reference cycle without content")
            seen.append(ref)
            schema = self.lookup(ref)
        return schema

    def audit(self, schema, where):
        """Fail closed on any keyword outside the supported subset."""
        stack = [(schema, where)]
        while stack:
            node, at = stack.pop()
            if isinstance(node, bool):
                continue
            if not isinstance(node, dict):
                raise Unsupported("invalid_schema", at, "schema must be an object or boolean")
            if id(node) in self._audited:
                continue
            self._audited.add(id(node))
            for key in sorted(node):
                if key.startswith("x-") or key in ANNOTATIONS:
                    continue
                if key not in VALIDATION:
                    raise Unsupported("unsupported_keyword", at, "keyword '{}' is outside the supported subset".format(key))
            if node.get("$schema") not in SUPPORTED_DIALECTS:
                raise Unsupported("unsupported_dialect", at, "dialect {} is not supported".format(node.get("$schema")))
            if "$ref" in node:
                stack.append((self.lookup(node["$ref"]), node["$ref"]))
            if isinstance(node.get("items"), list):
                raise Unsupported("unsupported_keyword", at, "tuple-form 'items' is outside the supported subset")
            if "pattern" in node:
                try:
                    re.compile(node["pattern"])
                except re.error as exc:
                    raise Unsupported("unsupported_pattern", at, "pattern does not compile: {}".format(exc))
            t = node.get("type")
            for name in t if isinstance(t, list) else [t] if t is not None else []:
                if name not in JSON_TYPES:
                    raise Unsupported("invalid_schema", at, "unknown type '{}'".format(name))
            for key in ("properties",):
                for name, sub in sorted((node.get(key) or {}).items()):
                    stack.append((sub, at + "/properties/" + name))
            for key in ("items", "additionalProperties"):
                if isinstance(node.get(key), (dict, bool)):
                    stack.append((node[key], at + "/" + key))
            for key in ("anyOf", "oneOf", "allOf"):
                for n, sub in enumerate(node.get(key) or []):
                    stack.append((sub, "{}/{}/{}".format(at, key, n)))


def json_type(value):
    if value is None:
        return "null"
    if isinstance(value, bool):
        return "boolean"
    if isinstance(value, int):
        return "integer"
    if isinstance(value, float):
        return "integer" if value.is_integer() else "number"
    if isinstance(value, str):
        return "string"
    if isinstance(value, list):
        return "array"
    if isinstance(value, dict):
        return "object"
    return "unknown"


def schema_types(schema):
    """Allowed JSON types, or None when unconstrained."""
    t = schema.get("type")
    if t is None:
        types = None
    else:
        types = set(t if isinstance(t, list) else [t])
    if types is not None and schema.get("nullable") is True:
        types.add("null")
    return types


def type_ok(types, value):
    if types is None:
        return True
    jt = json_type(value)
    return jt in types or (jt == "integer" and "number" in types)


def canonical(value):
    return json.dumps(value, sort_keys=True, separators=(",", ":"))


def child(path, key):
    return path + ("[]" if key is None else "." + key)


def validate(doc, schema, value, path="$", depth=0):
    """Return [(kind, instance_path, message)] for the supported subset."""
    if depth > 64:
        raise Unsupported("schema_too_deep", path, "validation exceeded depth 64")
    schema = doc.resolve(schema)
    if schema is True or schema == {}:
        return []
    if schema is False:
        return [("rejected_by_false_schema", path, "schema 'false' rejects every value")]
    errors = []
    types = schema_types(schema)
    if not type_ok(types, value):
        return [("type_mismatch", path, "{} is not of type {}".format(json_type(value), "/".join(sorted(types))))]
    if value is None and schema.get("nullable") is True and schema.get("type") is not None:
        return []
    if "const" in schema and canonical(schema["const"]) != canonical(value):
        errors.append(("const_mismatch", path, "{} != const {}".format(preview(value), preview(schema["const"]))))
    if "enum" in schema and canonical(value) not in {canonical(v) for v in schema["enum"]}:
        errors.append(("enum_mismatch", path, "{} is not one of {}".format(preview(value), preview(schema["enum"]))))
    jt = json_type(value)
    if jt in ("integer", "number"):
        lo, hi = schema.get("minimum"), schema.get("maximum")
        xlo, xhi = schema.get("exclusiveMinimum"), schema.get("exclusiveMaximum")
        if lo is not None and (value < lo or (xlo is True and value == lo)):
            errors.append(("below_minimum", path, "{} < minimum {}".format(value, lo)))
        if hi is not None and (value > hi or (xhi is True and value == hi)):
            errors.append(("above_maximum", path, "{} > maximum {}".format(value, hi)))
        if not isinstance(xlo, bool) and xlo is not None and value <= xlo:
            errors.append(("below_minimum", path, "{} <= exclusiveMinimum {}".format(value, xlo)))
        if not isinstance(xhi, bool) and xhi is not None and value >= xhi:
            errors.append(("above_maximum", path, "{} >= exclusiveMaximum {}".format(value, xhi)))
        m = schema.get("multipleOf")
        if m and not math.isclose(value / m, round(value / m), rel_tol=0, abs_tol=1e-9):
            errors.append(("not_multiple_of", path, "{} is not a multiple of {}".format(value, m)))
    if jt == "string":
        if "minLength" in schema and len(value) < schema["minLength"]:
            errors.append(("string_too_short", path, "length {} < minLength {}".format(len(value), schema["minLength"])))
        if "maxLength" in schema and len(value) > schema["maxLength"]:
            errors.append(("string_too_long", path, "length {} > maxLength {}".format(len(value), schema["maxLength"])))
        if "pattern" in schema and not re.search(schema["pattern"], value):
            errors.append(("pattern_mismatch", path, "{} does not match {}".format(preview(value), schema["pattern"])))
    if jt == "array":
        if "minItems" in schema and len(value) < schema["minItems"]:
            errors.append(("too_few_items", path, "{} items < minItems {}".format(len(value), schema["minItems"])))
        if "maxItems" in schema and len(value) > schema["maxItems"]:
            errors.append(("too_many_items", path, "{} items > maxItems {}".format(len(value), schema["maxItems"])))
        if schema.get("uniqueItems") and len({canonical(v) for v in value}) != len(value):
            errors.append(("duplicate_items", path, "items are not unique"))
        if "items" in schema:
            for item in value:
                errors.extend(validate(doc, schema["items"], item, child(path, None), depth + 1))
    if jt == "object":
        props = schema.get("properties") or {}
        for name in schema.get("required") or []:
            if name not in value:
                errors.append(("missing_required", child(path, name), "required property '{}' is missing".format(name)))
        if "minProperties" in schema and len(value) < schema["minProperties"]:
            errors.append(("too_few_properties", path, "fewer than minProperties"))
        if "maxProperties" in schema and len(value) > schema["maxProperties"]:
            errors.append(("too_many_properties", path, "more than maxProperties"))
        extra = schema.get("additionalProperties", True)
        for name in sorted(value):
            if name in props:
                errors.extend(validate(doc, props[name], value[name], child(path, name), depth + 1))
            elif extra is False:
                errors.append(("additional_property_rejected", child(path, name),
                               "property '{}' is not allowed (additionalProperties: false)".format(name)))
            elif isinstance(extra, dict):
                errors.extend(validate(doc, extra, value[name], child(path, name), depth + 1))
    for sub in schema.get("allOf") or []:
        errors.extend(validate(doc, sub, value, path, depth + 1))
    for key in ("anyOf", "oneOf"):
        if key not in schema:
            continue
        results = [validate(doc, sub, value, path, depth + 1) for sub in schema[key]]
        passing = sum(1 for r in results if not r)
        if passing == 0:
            fits = [r for sub, r in zip(schema[key], results)
                    if type_ok(schema_types(doc.resolve(sub)) if isinstance(doc.resolve(sub), dict) else None, value)]
            if len(fits) == 1:
                errors.extend(fits[0])
            else:
                errors.append(("no_branch_matched", path, "{} matches no {} branch".format(preview(value), key)))
        elif key == "oneOf" and passing > 1:
            errors.append(("multiple_branches_matched", path, "{} matches {} oneOf branches".format(preview(value), passing)))
    return errors


def merge_all_of(doc, schema):
    """Best-effort conjunction used only to seed witness generation."""
    merged = {k: v for k, v in schema.items() if k != "allOf"}
    for sub in schema.get("allOf") or []:
        sub = doc.resolve(sub)
        if not isinstance(sub, dict):
            continue
        if "allOf" in sub:
            sub = merge_all_of(doc, sub)
        for key, val in sub.items():
            if key == "properties":
                props = dict(merged.get("properties") or {})
                for name, s in val.items():
                    props[name] = {"allOf": [props[name], s]} if name in props else s
                merged["properties"] = props
            elif key == "required":
                merged["required"] = sorted(set(merged.get("required") or []) | set(val))
            elif key == "type" and "type" in merged:
                a = set(merged["type"] if isinstance(merged["type"], list) else [merged["type"]])
                b = set(val if isinstance(val, list) else [val])
                both = a & b or ({"integer"} if {"integer", "number"} <= (a | b) else set())
                merged["type"] = sorted(both)
            elif key not in merged:
                merged[key] = val
    return merged


def dedup(values):
    out, seen = [], set()
    for v in values:
        key = canonical(v)
        if key not in seen:
            seen.add(key)
            out.append(v)
    return out


def string_candidates(schema):
    fmt = schema.get("format")
    base = [FORMAT_SAMPLES.get(fmt, "compat"), "a", "A1", "compat-1", "0", "x" * 40]
    lo, hi = schema.get("minLength", 0), schema.get("maxLength")
    out = list(base)
    if lo:
        out.append("c" * lo)
    if hi is not None:
        out.append("m" * hi)
        out.extend(s[:hi] for s in base)
    if "pattern" in schema:
        out.extend(["abc", "ABC", "123", "a1", "a-b", "a_b", "a.b", "a@b.c", "aaa", "aaaaaaaaaa"])
    return out


def number_candidates(schema, integer):
    lo, hi = schema.get("minimum"), schema.get("maximum")
    xlo, xhi = schema.get("exclusiveMinimum"), schema.get("exclusiveMaximum")
    step = 1 if integer else 0.5
    out = [0, 7, -1, 1000000]
    if not integer:
        out.extend([0.5, 2.25])
    for bound, excl, sign in ((lo, xlo, 1), (hi, xhi, -1)):
        if bound is not None:
            out.append(bound + sign * step if excl is True else bound)
        if excl is not None and not isinstance(excl, bool):
            out.append(excl + sign * step)
    if lo is not None and hi is not None:
        out.append((lo + hi) // 2 if integer else (lo + hi) / 2)
    m = schema.get("multipleOf")
    if m:
        out = [round(v / m) * m for v in out] + [m]
    return [int(v) if integer and float(v).is_integer() else v for v in out]


def witnesses(doc, schema, depth=0):
    """Instances valid under `schema`, chosen to exercise each declared feature."""
    resolved = doc.resolve(schema)
    memo = doc.__dict__.setdefault("_witness_memo", {})
    key = (id(resolved), depth)
    if key not in memo:
        memo[key] = (resolved, _witnesses(doc, resolved, depth))
    return list(memo[key][1])


def _witnesses(doc, resolved, depth):
    if resolved is True or resolved == {}:
        return ["compat", 7, {"compat": True}, None]
    if resolved is False:
        return []
    if not isinstance(resolved, dict):
        return []
    s = merge_all_of(doc, resolved) if "allOf" in resolved else resolved
    cands = []
    for key in ("examples",):
        if isinstance(s.get(key), list):
            cands.extend(s[key])
    for key in ("example", "default"):
        if key in s:
            cands.append(s[key])
    if "const" in s:
        cands.append(s["const"])
    elif "enum" in s:
        cands.extend(s["enum"])
    elif "anyOf" in s or "oneOf" in s:
        for sub in s.get("anyOf") or s.get("oneOf"):
            if depth < MAX_DEPTH:
                cands.extend(witnesses(doc, sub, depth + 1))
    else:
        types = schema_types(s)
        if types is None:
            if "properties" in s or "required" in s or "additionalProperties" in s:
                types = {"object"}
            elif "items" in s:
                types = {"array"}
            elif any(k in s for k in ("minLength", "maxLength", "pattern", "format")):
                types = {"string"}
            elif any(k in s for k in ("minimum", "maximum", "multipleOf")):
                types = {"number"}
            else:
                types = {"string", "integer", "object", "null"}
        for t in sorted(types):
            if t == "null":
                cands.append(None)
            elif t == "boolean":
                cands.extend([True, False])
            elif t == "integer":
                cands.extend(number_candidates(s, True))
            elif t == "number":
                cands.extend(number_candidates(s, False))
            elif t == "string":
                cands.extend(string_candidates(s))
            elif t == "array":
                cands.extend(array_witnesses(doc, s, depth))
            elif t == "object":
                cands.extend(object_witnesses(doc, s, depth))
    valid = [c for c in dedup(cands) if not validate(doc, resolved, c)]
    if len(valid) > MAX_WITNESSES:
        doc.__dict__["truncated"] = doc.__dict__.get("truncated", 0) + 1
    return valid[:MAX_WITNESSES]


def array_witnesses(doc, s, depth):
    items = witnesses(doc, s["items"], depth + 1) if "items" in s and depth < MAX_DEPTH else ["compat", 7]
    lo = s.get("minItems", 0)
    out = []
    if lo == 0:
        out.append([])
    for w in items:
        out.append([w] * max(1, lo) if not s.get("uniqueItems") else [w])
    if len(items) >= 2:
        out.append(items[: max(2, lo)])
    if lo > 1 and s.get("uniqueItems"):
        out.append(items[:lo])
    return out


def object_witnesses(doc, s, depth):
    props = s.get("properties") or {}
    required = list(s.get("required") or [])
    extra = s.get("additionalProperties", True)
    per = {}
    for name in sorted(set(props) | set(required)):
        if depth >= MAX_DEPTH and name not in required:
            continue
        sub = props.get(name, extra if isinstance(extra, dict) else True)
        per[name] = witnesses(doc, sub, depth + 1)
    base = {}
    for name in required:
        if not per.get(name):
            return []
        base[name] = per[name][0]
    out = [dict(base)]
    full = dict(base)
    for name in sorted(per):
        if per[name]:
            full.setdefault(name, per[name][0])
    out.append(full)
    for name in sorted(per):
        for w in per[name][1:]:
            variant = dict(full)
            variant[name] = w
            out.append(variant)
        if name not in required and per[name]:
            variant = dict(base)
            variant[name] = per[name][0]
            out.append(variant)
    if extra is not False:
        ex = witnesses(doc, extra, depth + 1)[:1] if isinstance(extra, dict) else ["compat"]
        if ex:
            variant = dict(full)
            variant["compat_extra"] = ex[0]
            out.append(variant)
    return out


def at(where, path):
    return "{} {}".format(where, path) if where else path


def check_flow(report, ctx, where, writer_doc, writer, reader_doc, reader, extra_samples=()):
    """Every value `writer` permits must be accepted by `reader`."""
    writer_doc.audit(writer, where)
    reader_doc.audit(reader, where)
    ws = witnesses(writer_doc, writer)
    if not ws and doc_resolve_safe(writer_doc, writer) is not False:
        report.unsupported("witness_unavailable", where,
                           "cannot construct a value valid under the writer schema; add 'examples' to it")
        return
    report.count("witnesses", len(ws))
    if writer_doc.__dict__.pop("truncated", 0):
        report.warn("witnesses_truncated", where or "$", "witness set capped at {}; coverage is partial".format(MAX_WITNESSES))
    for w in list(extra_samples) + ws:
        for kind, path, msg in validate(reader_doc, reader, w):
            report.brk("{}.{}".format(ctx, kind), at(where, path),
                       "{} accepted by the writer is rejected by the reader: {}".format(preview(w, 80), msg), w)


def doc_resolve_safe(doc, schema):
    try:
        return doc.resolve(schema)
    except Unsupported:
        return None


def check_removed_properties(report, ctx, where, old_doc, old, new_doc, new, path="$", seen=None):
    """Properties the old reader declared that the new writer no longer emits."""
    seen = set() if seen is None else seen
    old, new = old_doc.resolve(old), new_doc.resolve(new)
    if not isinstance(old, dict) or not isinstance(new, dict) or (id(old), id(new)) in seen:
        return
    seen.add((id(old), id(new)))
    if "allOf" in old:
        old = merge_all_of(old_doc, old)
    if "allOf" in new:
        new = merge_all_of(new_doc, new)
    oprops, nprops = old.get("properties") or {}, new.get("properties") or {}
    required = set(old.get("required") or [])
    for name in sorted(oprops):
        if name not in nprops:
            if name not in required:
                report.brk("{}.property_removed".format(ctx), at(where, child(path, name)),
                           "declared property '{}' is no longer produced; readers built from the previous version lose it".format(name))
        else:
            check_removed_properties(report, ctx, where, old_doc, oprops[name], new_doc, nprops[name], child(path, name), seen)
    if isinstance(old.get("items"), dict) and isinstance(new.get("items"), dict):
        check_removed_properties(report, ctx, where, old_doc, old["items"], new_doc, new["items"], child(path, None), seen)
    if old.get("format") and new.get("format") != old.get("format"):
        report.warn("{}.format_changed".format(ctx), at(where, path),
                    "format '{}' became '{}'".format(old.get("format"), new.get("format")))


# --------------------------------------------------------------------------
# Kit: jsonschema
# --------------------------------------------------------------------------


def load_json(path, kit, label):
    try:
        with open(path, "rb") as fh:
            raw = fh.read()
    except OSError as exc:
        raise Unsupported("input_missing", label, "cannot read {}: {}".format(label, exc.strerror))
    try:
        return json.loads(raw.decode("utf-8"))
    except (UnicodeDecodeError, ValueError) as exc:
        raise Unsupported("unsupported_format", label, "{} is not JSON ({}); YAML is not supported".format(label, exc))


def sample_files(path):
    if not path:
        return []
    if os.path.isfile(path):
        return [path]
    out = []
    for dirpath, dirnames, filenames in os.walk(path):
        dirnames.sort()
        for f in sorted(filenames):
            if f.endswith(".json"):
                out.append(os.path.join(dirpath, f))
    return out


def run_jsonschema(args, report):
    prev = SchemaDoc(load_json(args.previous, "jsonschema", "previous"), "previous")
    cur = SchemaDoc(load_json(args.current, "jsonschema", "current"), "current")
    root_ptr = args.pointer or ""
    prev_root = prev.lookup("#" + root_ptr) if root_ptr else prev.root
    cur_root = cur.lookup("#" + root_ptr) if root_ptr else cur.root
    direction = args.direction
    samples = {"previous": [], "current": []}
    for side, path in (("previous", args.previous_samples), ("current", args.current_samples)):
        for f in sample_files(path):
            value = load_json(f, "jsonschema", os.path.basename(f))
            doc, root = (prev, prev_root) if side == "previous" else (cur, cur_root)
            errs = validate(doc, root, value)
            if errs:
                kind, ipath, msg = errs[0]
                report.unsupported("probe_invalid", "{} {}".format(os.path.basename(f), ipath),
                                   "{} sample is invalid under its own schema: {}".format(side, msg))
            samples[side].append(value)
            report.count(side + "_samples")
    if direction in ("backward", "full"):
        check_flow(report, "backward", "", prev, prev_root, cur, cur_root, samples["previous"])
    if direction in ("forward", "full"):
        check_flow(report, "forward", "", cur, cur_root, prev, prev_root, samples["current"])
        check_removed_properties(report, "forward", "", prev, prev_root, cur, cur_root)


# --------------------------------------------------------------------------
# Kit: openapi
# --------------------------------------------------------------------------

METHODS = ("get", "put", "post", "delete", "patch", "head", "options", "trace")
OPENAPI_TOP = {"openapi", "info", "servers", "paths", "components", "security", "tags", "externalDocs",
               "webhooks", "jsonSchemaDialect"}
PATH_KEYS = set(METHODS) | {"parameters", "summary", "description", "servers"}
OP_KEYS = {"tags", "summary", "description", "externalDocs", "operationId", "parameters", "requestBody",
           "responses", "callbacks", "deprecated", "security", "servers"}
PARAM_KEYS = {"name", "in", "description", "required", "deprecated", "allowEmptyValue", "style", "explode",
              "allowReserved", "schema", "example", "examples"}
JSON_MEDIA = re.compile(r"^application/(.+\+)?json$")
FORM_MEDIA = {"application/x-www-form-urlencoded", "multipart/form-data"}


def check_keys(obj, allowed, where):
    for key in sorted(obj):
        if key not in allowed and not key.startswith("x-"):
            raise Unsupported("unsupported_feature", where, "'{}' is outside the supported OpenAPI subset".format(key))


class Spec:
    def __init__(self, root, label):
        if not isinstance(root, dict):
            raise Unsupported("invalid_spec", label, "document is not an object")
        version = str(root.get("openapi", root.get("swagger", "")))
        if not re.match(r"^3\.[01]\.\d+$", version):
            raise Unsupported("unsupported_version", label, "OpenAPI version {!r} is not 3.0.x or 3.1.x".format(version))
        check_keys(root, OPENAPI_TOP, label)
        if root.get("webhooks"):
            raise Unsupported("unsupported_feature", label, "webhooks are outside the supported subset")
        dialect = root.get("jsonSchemaDialect")
        if dialect not in (None, "https://spec.openapis.org/oas/3.1/dialect/base"):
            raise Unsupported("unsupported_dialect", label, "jsonSchemaDialect {} is not supported".format(dialect))
        self.root = root
        self.doc = SchemaDoc(root, label)
        self.label = label
        self.ops = {}
        for template, item in sorted((root.get("paths") or {}).items()):
            if not isinstance(item, dict):
                raise Unsupported("invalid_spec", template, "path item is not an object")
            if "$ref" in item:
                raise Unsupported("unsupported_feature", template, "path item $ref is not supported")
            check_keys(item, PATH_KEYS, template)
            shared = item.get("parameters") or []
            for method in METHODS:
                if method in item:
                    op = item[method]
                    name = "{} {}".format(method.upper(), template)
                    check_keys(op, OP_KEYS, name)
                    if op.get("callbacks"):
                        raise Unsupported("unsupported_feature", name, "callbacks are outside the supported subset")
                    key = (method, re.sub(r"\{[^}]*\}", "{}", template))
                    if key in self.ops:
                        raise Unsupported("invalid_spec", name, "two path templates collide")
                    self.ops[key] = (name, template, op, self.params(name, template, shared, op.get("parameters") or []))

    def deref(self, obj):
        seen = 0
        while isinstance(obj, dict) and "$ref" in obj:
            seen += 1
            if seen > 16:
                raise Unsupported("ref_cycle", str(obj["$ref"]), "reference chain too deep")
            obj = self.doc.lookup(obj["$ref"])
        return obj

    def params(self, opname, template, shared, own):
        """Parameters keyed by location and name; path parameters by position."""
        slots = re.findall(r"\{([^}]*)\}", template)
        out = {}
        for raw in list(shared) + list(own):
            p = self.deref(raw)
            where = "{} parameter {}".format(opname, p.get("name"))
            check_keys(p, PARAM_KEYS | {"content"}, where)
            if "content" in p:
                raise Unsupported("unsupported_feature", where, "parameter 'content' is outside the supported subset")
            if p.get("in") not in ("path", "query", "header", "cookie"):
                raise Unsupported("invalid_spec", where, "parameter location {!r} is invalid".format(p.get("in")))
            name = p["name"].lower() if p["in"] == "header" else p["name"]
            if p["in"] == "path":
                if p["name"] not in slots:
                    raise Unsupported("invalid_spec", where, "path parameter is not in the template")
                name = "#{} {{{}}}".format(slots.index(p["name"]), p["name"])
            out = {k: v for k, v in out.items() if not (k[0] == p["in"] and k[1] == name)}
            out[(p["in"], name)] = p
        return out

    def body(self, op):
        body = self.deref(op.get("requestBody")) if op.get("requestBody") else None
        if not body:
            return False, {}
        return bool(body.get("required")), self.media(body.get("content") or {})

    def responses(self, op):
        out = {}
        for status, resp in sorted((op.get("responses") or {}).items()):
            resp = self.deref(resp)
            out[str(status)] = self.media(resp.get("content") or {})
        return out

    def media(self, content):
        return {mt: (self.deref(m) or {}).get("schema") for mt, m in sorted(content.items())}

    def security(self, op):
        sec = op.get("security", self.root.get("security"))
        return sorted(canonical(sorted(alt)) for alt in (sec or []))


def schema_media(mt):
    return bool(JSON_MEDIA.match(mt)) or mt in FORM_MEDIA


def run_openapi(args, report):
    prev = Spec(load_json(args.previous, "openapi", "previous"), "previous")
    cur = Spec(load_json(args.current, "openapi", "current"), "current")
    report.count("previous_operations", len(prev.ops))
    report.count("current_operations", len(cur.ops))
    for key in sorted(prev.ops):
        pname, _, pop, pparams = prev.ops[key]
        if key not in cur.ops:
            report.brk("operation_removed", pname, "operation is gone; previous clients calling it fail")
            continue
        cname, _, cop, cparams = cur.ops[key]
        compare_params(report, pname, prev, pparams, cur, cparams)
        compare_body(report, pname, prev, pop, cur, cop)
        compare_responses(report, pname, prev, pop, cur, cop)
        if prev.security(pop) != cur.security(cop):
            if not prev.security(pop) and cur.security(cop):
                report.brk("security_added", pname, "operation now requires authentication")
            else:
                report.warn("security_changed", pname, "security requirements changed")
    for key in sorted(set(cur.ops) - set(prev.ops)):
        report.count("added_operations")
    if args.probes:
        run_live(args, report, prev, cur)


def compare_params(report, opname, prev, pparams, cur, cparams):
    pslots = {k[1].split(" ")[0]: k for k in pparams if k[0] == "path"}
    for key in sorted(cparams):
        p = cparams[key]
        where = "{} {} parameter {}".format(opname, key[0], p["name"])
        old = pparams.get(key) if key[0] != "path" else pparams.get(pslots.get(key[1].split(" ")[0]))
        if old is None:
            if p.get("required"):
                report.brk("request.parameter_added_required", where, "new required parameter; previous clients do not send it")
            continue
        if p.get("required") and not old.get("required"):
            report.brk("request.parameter_became_required", where, "optional parameter became required")
        if "schema" in old and "schema" in p:
            check_flow(report, "request", where, prev.doc, old["schema"], cur.doc, p["schema"])
    for key in sorted(set(pparams) - set(cparams)):
        if key[0] == "path":
            continue
        report.warn("request.parameter_removed", "{} {} parameter {}".format(opname, key[0], key[1]),
                    "parameter is no longer declared; previous clients may still send it")


def compare_body(report, opname, prev, pop, cur, cop):
    preq, pmedia = prev.body(pop)
    creq, cmedia = cur.body(cop)
    if creq and not preq:
        report.brk("request.body_became_required", opname + " request", "request body became required")
    for mt in sorted(pmedia):
        where = "{} request {}".format(opname, mt)
        if mt not in cmedia:
            report.brk("request.media_type_removed", where, "previous clients send {} which is no longer accepted".format(mt))
            continue
        if pmedia[mt] is None or cmedia[mt] is None:
            if pmedia[mt] is not None or cmedia[mt] is not None:
                report.warn("request.schema_presence_changed", where, "schema added or removed")
            continue
        if not schema_media(mt):
            raise Unsupported("unsupported_media_type", where, "schemas for {} are outside the supported subset".format(mt))
        check_flow(report, "request", where, prev.doc, pmedia[mt], cur.doc, cmedia[mt])


def compare_responses(report, opname, prev, pop, cur, cop):
    presp, cresp = prev.responses(pop), cur.responses(cop)
    for status in sorted(cresp):
        where = "{} response {}".format(opname, status)
        if status not in presp:
            if status.startswith("2") and "default" not in presp:
                report.brk("response.success_status_added", where, "previous clients do not recognize this success status")
            continue
        for mt in sorted(cresp[status]):
            mwhere = "{} {}".format(where, mt)
            if mt not in presp[status]:
                if presp[status]:
                    report.brk("response.media_type_changed", mwhere, "previous clients do not accept {}".format(mt))
                continue
            old_schema, new_schema = presp[status][mt], cresp[status][mt]
            if old_schema is None or new_schema is None:
                continue
            if not schema_media(mt):
                raise Unsupported("unsupported_media_type", mwhere, "schemas for {} are outside the supported subset".format(mt))
            check_flow(report, "response", mwhere, cur.doc, new_schema, prev.doc, old_schema)
            check_removed_properties(report, "response", mwhere, prev.doc, old_schema, cur.doc, new_schema)
    for status in sorted(set(presp) - set(cresp)):
        report.warn("response.status_removed", "{} response {}".format(opname, status), "status is no longer documented")


# ---- live WSGI replay ------------------------------------------------------


def load_app(path, side):
    if os.path.isdir(path):
        cands = sorted(f for f in os.listdir(path) if f.endswith(".py"))
        if len(cands) != 1:
            raise Unsupported("invalid_app", side, "app directory must hold exactly one .py module")
        path = os.path.join(path, cands[0])
    loader = importlib.machinery.SourceFileLoader("compat_app_" + side, path)
    spec = importlib.util.spec_from_loader(loader.name, loader)
    module = importlib.util.module_from_spec(spec)
    try:
        spec.loader.exec_module(module)
    except Exception as exc:  # noqa: BLE001 - the app is consumer code
        raise Unsupported("invalid_app", side, "importing the {} app failed: {!r}".format(side, exc))
    app = getattr(module, "app", None)
    if not callable(app):
        raise Unsupported("invalid_app", side, "{} module does not define a WSGI callable 'app'".format(side))
    return app


def wsgi_call(app, req):
    from urllib.parse import urlencode

    body = b""
    headers = dict(req.get("headers") or {})
    if "body" in req:
        body = json.dumps(req["body"], sort_keys=True).encode()
        headers.setdefault("Content-Type", "application/json")
    environ = {
        "REQUEST_METHOD": req["method"].upper(), "PATH_INFO": req["path"], "SCRIPT_NAME": "",
        "QUERY_STRING": urlencode(sorted((req.get("query") or {}).items()), doseq=True),
        "SERVER_NAME": "compat.invalid", "SERVER_PORT": "80", "SERVER_PROTOCOL": "HTTP/1.1",
        "wsgi.version": (1, 0), "wsgi.url_scheme": "http", "wsgi.input": io.BytesIO(body),
        "wsgi.errors": io.StringIO(), "wsgi.multithread": False, "wsgi.multiprocess": False,
        "wsgi.run_once": True, "CONTENT_LENGTH": str(len(body)),
    }
    for name, value in headers.items():
        if name.lower() == "content-type":
            environ["CONTENT_TYPE"] = value
        else:
            environ["HTTP_" + name.upper().replace("-", "_")] = value
    captured = {}

    def start_response(status, response_headers, exc_info=None):
        captured["status"] = status
        captured["headers"] = {k.lower(): v for k, v in response_headers}

    chunks = app(environ, start_response)
    try:
        raw = b"".join(chunks)
    finally:
        if hasattr(chunks, "close"):
            chunks.close()
    status = captured.get("status", "000").split()[0]
    ctype = captured.get("headers", {}).get("content-type", "").split(";")[0].strip()
    value = _MISSING
    if raw and JSON_MEDIA.match(ctype):
        try:
            value = json.loads(raw.decode())
        except ValueError:
            value = _MISSING
    return status, ctype, value


def match_op(spec, method, path):
    for (m, norm), entry in spec.ops.items():
        if m != method.lower():
            continue
        pattern = "^" + re.escape(norm).replace(r"\{\}", "[^/]+") + "$"
        if re.match(pattern, path):
            return entry
    return None


def response_schema(spec, op, status, ctype):
    """(documented, media_ok, schema) for an observed status and content type."""
    resp = spec.responses(op)
    media = resp.get(status) if status in resp else resp.get(status[0] + "XX", resp.get("default"))
    if media is None:
        return False, False, None
    if not media:
        return True, True, None
    return True, ctype in media, media.get(ctype)


EXCHANGE_KEYS = {"name", "method", "path", "query", "headers", "body", "expect_status", "invalid_request"}


def missing_keys(old, new, path="$"):
    """Object keys present in the previous response but absent in the current one."""
    out = []
    if isinstance(old, dict) and isinstance(new, dict):
        for key in sorted(old):
            if key not in new:
                out.append(child(path, key))
            else:
                out.extend(missing_keys(old[key], new[key], child(path, key)))
    elif isinstance(old, list) and isinstance(new, list):
        for o, n in zip(old, new):
            out.extend(p for p in missing_keys(o, n, child(path, None)) if p not in out)
    return out


def run_live(args, report, prev, cur):
    probes = load_json(args.probes, "openapi", "probes")
    exchanges = probes.get("exchanges") if isinstance(probes, dict) else None
    if not isinstance(exchanges, list) or not exchanges:
        raise Unsupported("probe_invalid", "probes", "probes file needs a non-empty 'exchanges' list")
    apps = {}
    for side, path in (("previous", args.previous_app), ("current", args.current_app)):
        if not path:
            raise Unsupported("probe_invalid", side, "recorded exchanges need both previous_app and current_app")
        apps[side] = load_app(path, side)
    for n, ex in enumerate(exchanges):
        name = ex.get("name") or "exchange {}".format(n)
        where = "live {}".format(name)
        if not isinstance(ex.get("method"), str) or not isinstance(ex.get("path"), str):
            raise Unsupported("probe_invalid", where, "exchange needs 'method' and 'path'")
        unknown = set(ex) - EXCHANGE_KEYS
        if unknown:
            raise Unsupported("probe_invalid", where, "unknown exchange keys: {}".format(", ".join(sorted(unknown))))
        entry = match_op(prev, ex["method"], ex["path"])
        if entry is None:
            raise Unsupported("probe_invalid", where, "request does not match any previous operation")
        opname, _, pop, pparams = entry
        for (loc, pname), p in sorted(pparams.items()):
            if loc == "query":
                q = ex.get("query") or {}
                if p.get("required") and pname not in q:
                    raise Unsupported("probe_invalid", where, "required query parameter '{}' missing".format(pname))
        if "body" in ex and ex.get("invalid_request") is not True:
            _, media = prev.body(pop)
            schema = media.get("application/json")
            errs = validate(prev.doc, schema, ex["body"]) if schema is not None else []
            if errs:
                raise Unsupported("probe_invalid", where, "recorded body is invalid under previous spec: " + errs[0][2])
        results = {}
        for side in ("previous", "current"):
            try:
                results[side] = wsgi_call(apps[side], ex)
            except Exception as exc:  # noqa: BLE001 - consumer app
                if side == "previous":
                    raise Unsupported("probe_invalid", where, "previous app raised {!r}".format(exc))
                report.brk("live.app_error", where, "current app raised {!r}".format(exc))
        report.count("live_exchanges")
        if "current" not in results:
            continue
        pstatus, pctype, pbody = results["previous"]
        documented, media_ok, schema = response_schema(prev, pop, pstatus, pctype)
        if not documented or not media_ok or (schema is not None and (pbody is _MISSING or validate(prev.doc, schema, pbody))):
            raise Unsupported("probe_invalid", where,
                              "previous app answered {} which the previous spec does not describe".format(pstatus))
        if "expect_status" in ex and str(ex["expect_status"]) != pstatus:
            raise Unsupported("probe_invalid", where, "previous app answered {} but the recording expects {}".format(
                pstatus, ex["expect_status"]))
        cstatus, cctype, cbody = results["current"]
        if pstatus[0] != cstatus[0] or (pstatus != cstatus and pstatus.startswith("2")):
            report.brk("live.status_changed", where, "previous app answered {}, current answers {}".format(pstatus, cstatus))
            continue
        documented, media_ok, schema = response_schema(prev, pop, cstatus, cctype)
        if not documented:
            report.brk("live.status_undocumented", where, "status {} is not in the previous spec".format(cstatus))
            continue
        if not media_ok:
            report.brk("live.media_type_changed", where, "current app answered {} which previous clients do not accept".format(cctype or "no content type"))
            continue
        if schema is not None:
            if cbody is _MISSING:
                report.brk("live.body_not_json", where, "current app returned non-JSON {}".format(cctype or "body"))
                continue
            for kind, path, msg in validate(prev.doc, schema, cbody):
                report.brk("live." + kind, "{} {}".format(where, path), "current response breaks the previous contract: " + msg, cbody)
            for path in missing_keys(pbody, cbody):
                report.brk("live.property_missing", "{} {}".format(where, path),
                           "previous app returned {}, current app omits it".format(path))
        centry = match_op(cur, ex["method"], ex["path"])
        if centry is not None:
            ok, cmedia_ok, cschema = response_schema(cur, centry[2], cstatus, cctype)
            if not ok or not cmedia_ok:
                report.brk("live.current_spec_drift", where, "current app answered {} which the current spec omits".format(cstatus))
            elif cschema is not None and cbody is not _MISSING:
                for kind, path, msg in validate(cur.doc, cschema, cbody):
                    report.brk("live.current_spec_drift", "{} {}".format(where, path),
                               "current app violates its own current spec: " + msg)


# --------------------------------------------------------------------------
# Kit: cli
# --------------------------------------------------------------------------

STDOUT_MODES = ("exact", "json_superset", "lines_superset", "ignore")


def prepare_exe(path, tmp, side):
    if not os.path.isfile(path):
        raise Unsupported("input_missing", side, "{} executable is missing".format(side))
    dest = os.path.join(tmp, side, os.path.basename(path))
    os.makedirs(os.path.dirname(dest), exist_ok=True)
    with open(path, "rb") as src, open(dest, "wb") as dst:
        dst.write(src.read())
    os.chmod(dest, stat.S_IRUSR | stat.S_IWUSR | stat.S_IXUSR)
    return dest


def run_case(argv0, case, interpreter, cwd, timeout):
    cmd = list(interpreter) + [argv0] + [str(a) for a in case.get("argv") or []]
    env = {"PATH": os.environ.get("PATH", "/usr/bin:/bin"), "LC_ALL": "C", "TZ": "UTC", "HOME": cwd}
    env.update({str(k): str(v) for k, v in (case.get("env") or {}).items()})
    try:
        proc = subprocess.run(cmd, input=(case.get("stdin") or "").encode(), stdout=subprocess.PIPE,
                              stderr=subprocess.PIPE, cwd=cwd, env=env, timeout=timeout)
    except subprocess.TimeoutExpired:
        return {"timeout": True}
    except OSError as exc:
        return {"oserror": str(exc)}
    return {"exit": proc.returncode, "stdout": proc.stdout.decode("utf-8", "replace"),
            "stderr": proc.stderr.decode("utf-8", "replace")}


def json_superset(report, where, old, new, path="$"):
    if isinstance(old, dict):
        if not isinstance(new, dict):
            report.brk("json_type_changed", "{} {}".format(where, path), "object became {}".format(json_type(new)))
            return
        for key in sorted(old):
            if key not in new:
                report.brk("json_field_removed", "{} {}".format(where, child(path, key)), "field '{}' disappeared".format(key))
            else:
                json_superset(report, where, old[key], new[key], child(path, key))
    elif isinstance(old, list):
        if not isinstance(new, list):
            report.brk("json_type_changed", "{} {}".format(where, path), "array became {}".format(json_type(new)))
            return
        if len(new) < len(old):
            report.brk("json_items_missing", "{} {}".format(where, path), "{} items became {}".format(len(old), len(new)))
        for o, n in zip(old, new):
            json_superset(report, where, o, n, child(path, None))
    else:
        if json_type(old) != json_type(new) and not {json_type(old), json_type(new)} <= {"integer", "number"}:
            report.brk("json_type_changed", "{} {}".format(where, path), "{} became {}".format(json_type(old), json_type(new)))
        elif old != new:
            report.brk("json_value_changed", "{} {}".format(where, path), "{} became {}".format(preview(old), preview(new)))


def run_cli(args, report):
    cases_doc = load_json(args.cases, "cli", "cases")
    cases = cases_doc.get("cases") if isinstance(cases_doc, dict) else None
    if not isinstance(cases, list) or not cases:
        raise Unsupported("probe_invalid", "cases", "cases file needs a non-empty 'cases' list")
    interpreter = cases_doc.get("interpreter") or args.interpreter or []
    if isinstance(interpreter, str):
        interpreter = interpreter.split()
    timeout = float(cases_doc.get("timeout_seconds", 20))
    names = set()
    with tempfile.TemporaryDirectory(prefix="compat-cli-") as tmp:
        exes = {side: prepare_exe(p, tmp, side) for side, p in (("previous", args.previous), ("current", args.current))}
        for n, case in enumerate(cases):
            name = case.get("name") or "case {}".format(n)
            if name in names:
                raise Unsupported("probe_invalid", name, "duplicate case name")
            names.add(name)
            mode = case.get("stdout", "exact")
            if mode not in STDOUT_MODES:
                raise Unsupported("probe_invalid", name, "stdout mode {!r} is not one of {}".format(mode, ", ".join(STDOUT_MODES)))
            unknown = set(case) - {"name", "argv", "stdin", "env", "stdout", "expect_exit", "exit"}
            if unknown:
                raise Unsupported("probe_invalid", name, "unknown case keys: {}".format(", ".join(sorted(unknown))))
            res = {}
            for side in ("previous", "current"):
                work = os.path.join(tmp, "work-" + side, str(n))
                os.makedirs(work)
                res[side] = run_case(exes[side], case, interpreter, work, timeout)
            old, new = res["previous"], res["current"]
            if "exit" not in old:
                raise Unsupported("probe_invalid", name, "previous executable did not complete: {}".format(
                    "timeout" if old.get("timeout") else old.get("oserror")))
            if old["exit"] < 0:
                raise Unsupported("probe_invalid", name, "previous executable died with signal {}".format(-old["exit"]))
            if "expect_exit" in case and old["exit"] != case["expect_exit"]:
                raise Unsupported("probe_invalid", name, "previous exited {} but the case records {}: {}".format(
                    old["exit"], case["expect_exit"], old["stderr"].strip()[-200:]))
            report.count("cases")
            if "exit" not in new:
                report.brk("timeout" if new.get("timeout") else "not_executable", name,
                           "current executable did not complete: {}".format(new.get("oserror", "timeout")))
                continue
            if new["exit"] < 0:
                report.brk("crashed", name, "current executable died with signal {}".format(-new["exit"]))
                continue
            if case.get("exit", "equal") == "equal" and new["exit"] != old["exit"]:
                report.brk("exit_changed", name, "exit {} became {}: {}".format(old["exit"], new["exit"], new["stderr"].strip()[-200:]))
            if mode == "exact" and old["stdout"] != new["stdout"]:
                o, c = old["stdout"].splitlines(), new["stdout"].splitlines()
                line = next((i for i, (a, b) in enumerate(zip(o, c)) if a != b), min(len(o), len(c)))
                report.brk("stdout_changed", "{} line {}".format(name, line + 1), "{} became {}".format(
                    preview(o[line] if line < len(o) else "<eof>"), preview(c[line] if line < len(c) else "<eof>")))
            elif mode == "lines_superset":
                missing = [l for l in old["stdout"].splitlines() if l not in set(new["stdout"].splitlines())]
                for l in missing[:5]:
                    report.brk("stdout_line_missing", name, "line {} disappeared".format(preview(l)))
            elif mode == "json_superset":
                try:
                    o = json.loads(old["stdout"])
                except ValueError:
                    raise Unsupported("probe_invalid", name, "previous stdout is not JSON")
                try:
                    c = json.loads(new["stdout"])
                except ValueError:
                    report.brk("json_invalid", name, "current stdout is not JSON: {}".format(preview(new["stdout"][:80])))
                    continue
                json_superset(report, name, o, c)


# --------------------------------------------------------------------------
# Kit: protobuf
# --------------------------------------------------------------------------

WIRE_CLASS = {
    "int32": "varint", "int64": "varint", "uint32": "varint", "uint64": "varint", "bool": "varint",
    "enum": "varint", "sint32": "zigzag", "sint64": "zigzag", "fixed32": "i32", "sfixed32": "i32",
    "float": "i32", "fixed64": "i64", "sfixed64": "i64", "double": "i64", "string": "len",
    "bytes": "len", "message": "len",
}


def load_protobuf(pylib):
    os.environ["PROTOCOL_BUFFERS_PYTHON_IMPLEMENTATION"] = "python"
    if pylib:
        sys.path.insert(0, os.path.abspath(pylib))
    try:
        from google.protobuf import descriptor_pb2, descriptor_pool, message_factory  # noqa: F401
    except ImportError as exc:
        raise Unsupported("runtime_missing", "protobuf", "Python protobuf runtime is unavailable: {}".format(exc))
    return descriptor_pb2, descriptor_pool, message_factory


class ProtoSchema:
    def __init__(self, raw, label, modules):
        descriptor_pb2, descriptor_pool, message_factory = modules
        self.mf = message_factory
        fds = descriptor_pb2.FileDescriptorSet()
        try:
            fds.ParseFromString(raw)
        except Exception as exc:  # noqa: BLE001
            raise Unsupported("invalid_descriptor_set", label, "not a FileDescriptorSet: {}".format(exc))
        if not fds.file:
            raise Unsupported("invalid_descriptor_set", label, "descriptor set is empty")
        self.FD = descriptor_pb2.FieldDescriptorProto
        self.pool = descriptor_pool.DescriptorPool()
        self.messages, self.enums, self.methods = {}, {}, {}
        self.label = label
        for f in fds.file:
            syntax = f.syntax or "proto2"
            if syntax not in ("proto2", "proto3"):
                raise Unsupported("unsupported_syntax", f.name, "syntax {!r} (editions) is not supported".format(syntax))
            if f.extension:
                raise Unsupported("unsupported_feature", f.name, "extensions are not supported")
            try:
                self.pool.AddSerializedFile(f.SerializeToString())
            except Exception as exc:  # noqa: BLE001
                raise Unsupported("invalid_descriptor_set", f.name, "descriptor pool rejected file: {}".format(exc))
            pkg = "." + f.package if f.package else ""
            builtin = f.name.startswith("google/protobuf/")
            for m in f.message_type:
                self._message(m, pkg, syntax, builtin)
            for e in f.enum_type:
                self._enum(e, pkg)
            for svc in f.service:
                for meth in svc.method:
                    self.methods["{}.{}/{}".format(pkg, svc.name, meth.name)[1:]] = meth

    def _message(self, m, scope, syntax, builtin):
        full = "{}.{}".format(scope, m.name)
        if m.extension or m.extension_range:
            raise Unsupported("unsupported_feature", full[1:], "extensions are not supported")
        for fld in m.field:
            if fld.type == self.FD.TYPE_GROUP:
                raise Unsupported("unsupported_feature", "{}.{}".format(full[1:], fld.name), "groups are not supported")
        reserved = [(r.start, r.end) for r in m.reserved_range]
        self.messages[full[1:]] = {"proto": m, "syntax": syntax, "reserved": reserved,
                                   "reserved_names": set(m.reserved_name), "builtin": builtin,
                                   "map": m.options.map_entry}
        for nested in m.nested_type:
            self._message(nested, full, syntax, builtin)
        for e in m.enum_type:
            self._enum(e, full)

    def _enum(self, e, scope):
        full = "{}.{}".format(scope, e.name)[1:]
        self.enums[full] = {"values": {v.number: v.name for v in e.value},
                            "reserved": [(r.start, r.end) for r in e.reserved_range]}

    def type_name(self, fld):
        name = self.FD.Type.Name(fld.type)[5:].lower()
        return name

    def label_of(self, fld):
        if fld.label == self.FD.LABEL_REPEATED:
            return "repeated"
        if fld.label == self.FD.LABEL_REQUIRED:
            return "required"
        return "singular"

    def cls(self, full):
        return self.mf.GetMessageClass(self.pool.FindMessageTypeByName(full))


def run_protobuf(args, report):
    modules = load_protobuf(args.pylib)
    with open(args.previous, "rb") as fh:
        prev = ProtoSchema(fh.read(), "previous", modules)
    with open(args.current, "rb") as fh:
        cur = ProtoSchema(fh.read(), "current", modules)
    json_rules = args.rules == "wire_json"
    for name in sorted(prev.messages):
        pm = prev.messages[name]
        if pm["builtin"]:
            continue
        if name not in cur.messages:
            if not pm["map"]:
                report.brk("message_removed", name, "message type is gone")
            continue
        compare_message(report, name, prev, pm, cur, cur.messages[name], json_rules)
    for name in sorted(prev.enums):
        if name not in cur.enums:
            report.brk("enum_removed", name, "enum type is gone")
            continue
        pe, ce = prev.enums[name], cur.enums[name]
        for num, vname in sorted(pe["values"].items()):
            if num not in ce["values"]:
                if any(a <= num <= b for a, b in ce["reserved"]):
                    report.warn("enum_value_reserved", "{}={}".format(name, num), "value removed and reserved")
                else:
                    report.brk("enum_value_removed", "{}.{}".format(name, vname), "enum number {} is gone without a reservation".format(num))
            elif ce["values"][num] != vname and json_rules:
                report.brk("enum_value_renamed", "{}.{}".format(name, vname),
                           "number {} is now '{}'; ProtoJSON and text clients break".format(num, ce["values"][num]))
    for name in sorted(prev.methods):
        pmeth = prev.methods[name]
        cmeth = cur.methods.get(name)
        if cmeth is None:
            report.brk("method_removed", name, "RPC method is gone")
            continue
        if (pmeth.input_type, pmeth.output_type) != (cmeth.input_type, cmeth.output_type):
            report.brk("method_signature_changed", name, "{} -> {} became {} -> {}".format(
                pmeth.input_type[1:], pmeth.output_type[1:], cmeth.input_type[1:], cmeth.output_type[1:]))
        if (pmeth.client_streaming, pmeth.server_streaming) != (cmeth.client_streaming, cmeth.server_streaming):
            report.brk("method_streaming_changed", name, "streaming mode changed")
    for name in sorted(prev.messages):
        pm = prev.messages[name]
        if pm["builtin"] or pm["map"] or name not in cur.messages:
            continue
        for writer, reader, direction in ((prev, cur, "backward"), (cur, prev, "forward")):
            if args.direction not in (direction, "full"):
                continue
            wire_round_trip(report, name, writer, reader, direction)


def compare_message(report, name, prev, pm, cur, cm, json_rules):
    pfields = {f.number: f for f in pm["proto"].field}
    cfields = {f.number: f for f in cm["proto"].field}
    for num in sorted(pfields):
        pf = pfields[num]
        where = "{}.{}".format(name, pf.name)
        cf = cfields.get(num)
        if cf is None:
            if any(a <= num < b for a, b in cm["reserved"]):
                report.warn("field_removed_reserved", where, "field {} removed and reserved".format(num))
            else:
                report.brk("field_removed_unreserved", where,
                           "field number {} is gone without a reservation; it can be reused with another type".format(num))
            continue
        pt, ct = prev.type_name(pf), cur.type_name(cf)
        if WIRE_CLASS.get(pt) != WIRE_CLASS.get(ct):
            report.brk("field_wire_type_changed", where, "{} ({}) became {} ({})".format(pt, WIRE_CLASS.get(pt), ct, WIRE_CLASS.get(ct)))
        elif pt != ct and not (pt in ("string", "bytes") and ct in ("string", "bytes")):
            report.warn("field_type_changed", where, "{} became {} with the same wire encoding".format(pt, ct))
        elif pt == "message" and pf.type_name != cf.type_name:
            report.brk("field_message_type_changed", where, "{} became {}".format(pf.type_name[1:], cf.type_name[1:]))
        elif pt == "enum" and pf.type_name != cf.type_name:
            report.brk("field_enum_type_changed", where, "{} became {}".format(pf.type_name[1:], cf.type_name[1:]))
        pl, cl = prev.label_of(pf), cur.label_of(cf)
        if pl != cl:
            report.brk("field_cardinality_changed", where, "{} became {}".format(pl, cl))
        if (pf.oneof_index if pf.HasField("oneof_index") and not pf.proto3_optional else None) != \
                (cf.oneof_index if cf.HasField("oneof_index") and not cf.proto3_optional else None):
            report.brk("field_oneof_changed", where, "field moved into or out of a oneof")
        if pf.name != cf.name or pf.json_name != cf.json_name:
            if json_rules:
                report.brk("field_renamed", where, "now '{}' (json '{}'); ProtoJSON clients break".format(cf.name, cf.json_name))
            else:
                report.warn("field_renamed", where, "now '{}'".format(cf.name))
    for num in sorted(set(cfields) - set(pfields)):
        cf = cfields[num]
        if cur.label_of(cf) == "required":
            report.brk("required_field_added", "{}.{}".format(name, cf.name), "proto2 required field added")


def proto_value(schema, fld, variant, depth, path):
    t = schema.type_name(fld)
    n = fld.number + variant
    if t in ("int64", "uint64", "sint64", "fixed64", "sfixed64"):
        return 2 ** 33 + n
    if t in ("int32", "uint32", "sint32", "fixed32", "sfixed32"):
        return 1000 + n
    if t == "float":
        return 1.5 + n
    if t == "double":
        return 2.25 + n
    if t == "bool":
        return True
    if t == "string":
        return "s{}".format(n)
    if t == "bytes":
        return "b{}".format(n).encode()
    if t == "enum":
        values = sorted(schema.enums.get(fld.type_name[1:], {}).get("values", {0: ""}))
        return values[-1] if variant == 0 or len(values) < 2 else values[-2]
    return None


def populate(schema, msg, full, depth, variant=0, stack=()):
    info = schema.messages[full]
    seen_oneofs = {}
    for fld in sorted(info["proto"].field, key=lambda f: f.number):
        if fld.HasField("oneof_index") and not fld.proto3_optional:
            pos = seen_oneofs.setdefault(fld.oneof_index, [])
            pos.append(fld.number)
            if len(pos) - 1 != variant % max(1, len(oneof_members(info, fld.oneof_index))):
                continue
        t = schema.type_name(fld)
        repeated = fld.label == schema.FD.LABEL_REPEATED
        if t == "message":
            sub = fld.type_name[1:]
            sub_info = schema.messages.get(sub)
            if sub_info is None or sub in stack or depth >= 3:
                continue
            if sub_info["map"]:
                kf, vf = sorted(sub_info["proto"].field, key=lambda f: f.number)
                key = proto_value(schema, kf, 0, depth, "")
                target = getattr(msg, fld.name)
                if schema.type_name(vf) == "message":
                    populate(schema, target[key], vf.type_name[1:], depth + 1, 0, stack + (full,))
                else:
                    target[key] = proto_value(schema, vf, 0, depth, "")
                continue
            if repeated:
                for i in range(2):
                    populate(schema, getattr(msg, fld.name).add(), sub, depth + 1, i, stack + (full,))
            else:
                populate(schema, getattr(msg, fld.name), sub, depth + 1, 0, stack + (full,))
                getattr(msg, fld.name).SetInParent()
            continue
        if repeated:
            getattr(msg, fld.name).extend([proto_value(schema, fld, i, depth, "") for i in range(2)])
        else:
            setattr(msg, fld.name, proto_value(schema, fld, 0, depth, ""))


def oneof_members(info, index):
    return [f for f in info["proto"].field if f.HasField("oneof_index") and f.oneof_index == index and not f.proto3_optional]


def normalize(schema, msg, full):
    """Field-number keyed view of a message, so names never matter on the wire."""
    info = schema.messages[full]
    out = {}
    for fld in info["proto"].field:
        t = schema.type_name(fld)
        repeated = fld.label == schema.FD.LABEL_REPEATED
        value = getattr(msg, fld.name)
        if t == "message":
            sub = schema.messages.get(fld.type_name[1:])
            if sub and sub["map"]:
                vf = sorted(sub["proto"].field, key=lambda f: f.number)[1]
                if schema.type_name(vf) == "message":
                    out[fld.number] = {str(k): normalize(schema, v, vf.type_name[1:]) for k, v in value.items()}
                else:
                    out[fld.number] = {str(k): v for k, v in value.items()} or None
                out[fld.number] = out[fld.number] or None
            elif repeated:
                out[fld.number] = [normalize(schema, v, fld.type_name[1:]) for v in value] or None
            else:
                out[fld.number] = normalize(schema, value, fld.type_name[1:]) if msg.HasField(fld.name) else None
        elif repeated:
            out[fld.number] = [canonical_scalar(t, v) for v in value] or None
        else:
            out[fld.number] = canonical_scalar(t, value)
    return out


def canonical_scalar(t, value):
    if t == "bytes" and isinstance(value, bytes):
        return value.decode("latin-1")
    if t in ("float", "double"):
        return float(value)
    if isinstance(value, bool):
        return value
    return value


def field_names(schema, full):
    return {f.number: f.name for f in schema.messages[full]["proto"].field}


def nested_messages(writer, reader, name):
    """Field numbers whose (unchanged) message type gets its own round trip."""
    out = set()
    rfields = {f.number: f for f in reader.messages[name]["proto"].field}
    for f in writer.messages[name]["proto"].field:
        r = rfields.get(f.number)
        if r is None or f.type_name != r.type_name or writer.type_name(f) != "message" or reader.type_name(r) != "message":
            continue
        sub = f.type_name[1:]
        if sub in writer.messages and sub in reader.messages and not writer.messages[sub]["map"]:
            out.add(f.number)
    return out


def wire_round_trip(report, name, writer, reader, direction):
    wcls, rcls = writer.cls(name), reader.cls(name)
    oneof_max = max([len(oneof_members(writer.messages[name], i)) for i in range(len(writer.messages[name]["proto"].oneof_decl))] or [1])
    for variant in range(max(1, oneof_max)):
        wmsg = wcls()
        try:
            populate(writer, wmsg, name, 0, variant)
        except (TypeError, ValueError) as exc:
            raise Unsupported("probe_invalid", name, "cannot populate writer message: {}".format(exc))
        data = wmsg.SerializeToString(deterministic=True)
        report.count("wire_round_trips")
        try:
            rmsg = rcls.FromString(data)
        except Exception as exc:  # noqa: BLE001 - DecodeError across runtimes
            report.brk("{}.wire_decode_failed".format(direction), name,
                       "reader cannot decode writer bytes: {}".format(exc), data.hex())
            continue
        wn, rn = normalize(writer, wmsg, name), normalize(reader, rmsg, name)
        wnames, rnames = field_names(writer, name), field_names(reader, name)
        nested = nested_messages(writer, reader, name)
        for num in sorted(set(wn) & set(rn)):
            if wn[num] is None and rn[num] is None:
                continue
            if num in nested:
                continue
            if canonical(wn[num]) != canonical(rn[num]):
                report.brk("{}.wire_value_mismatch".format(direction), "{}.{}".format(name, rnames[num]),
                           "writer field {} '{}' sent {} but the reader decoded {}".format(
                               num, wnames[num], preview(wn[num], 60), preview(rn[num], 60)))
        wnums = {v: k for k, v in wnames.items()}
        for fname, rnum in sorted((v, k) for k, v in rnames.items()):
            wnum = wnums.get(fname)
            if wnum is None or wnum == rnum or wn.get(wnum) is None or rnum in nested:
                continue
            if canonical(wn[wnum]) != canonical(rn.get(rnum)):
                report.brk("{}.wire_value_lost".format(direction), "{}.{}".format(name, fname),
                           "writer sent '{}' as field {} but the reader reads it from field {} and sees {}".format(
                               fname, wnum, rnum, preview(rn.get(rnum), 60)))
        dropped = sorted(n for n in wn if n not in rn and wn[n] is not None)
        if dropped:
            again = wcls.FromString(rmsg.SerializeToString(deterministic=True))
            back = normalize(writer, again, name)
            for num in dropped:
                if canonical(back.get(num)) != canonical(wn[num]):
                    report.brk("{}.unknown_field_dropped".format(direction), "{}.{}".format(name, wnames[num]),
                               "reader does not preserve unknown field {} when re-serializing".format(num))


# --------------------------------------------------------------------------
# Entry point
# --------------------------------------------------------------------------


def build_parser():
    p = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    p.add_argument("kit", choices=("openapi", "jsonschema", "cli", "protobuf"))
    p.add_argument("--previous", required=True, help="previous version input")
    p.add_argument("--current", required=True, help="current version input")
    p.add_argument("--expect", action="append", default=[], metavar="CODE[@WHERE]",
                   help="pass only if the versions break for exactly these causes")
    p.add_argument("--accept", action="append", default=[], metavar="CODE[@WHERE]",
                   help="acknowledged break; fails if it no longer matches anything")
    p.add_argument("--report", help="write the JSON report here")
    p.add_argument("--direction", choices=("backward", "forward", "full"), default="full")
    p.add_argument("--pointer", help="jsonschema: JSON pointer of the root schema in both documents")
    p.add_argument("--previous-samples", help="jsonschema: recorded previous-version instances")
    p.add_argument("--current-samples", help="jsonschema: recorded current-version instances")
    p.add_argument("--probes", help="openapi: recorded exchanges JSON for live replay")
    p.add_argument("--previous-app", help="openapi: previous WSGI module")
    p.add_argument("--current-app", help="openapi: current WSGI module")
    p.add_argument("--cases", help="cli: cases JSON")
    p.add_argument("--interpreter", default="", help="cli: interpreter prefix, e.g. 'python3 -I'")
    p.add_argument("--pylib", help="protobuf: directory holding the google.protobuf runtime")
    p.add_argument("--rules", choices=("wire", "wire_json"), default="wire_json", help="protobuf rule set")
    return p


def main(argv=None, out=None):
    args = build_parser().parse_args(argv)
    if args.kit == "cli" and not args.cases:
        raise SystemExit("compat cli: --cases is required")
    report = Report(args.kit)
    runner = {"openapi": run_openapi, "jsonschema": run_jsonschema, "cli": run_cli, "protobuf": run_protobuf}[args.kit]
    try:
        runner(args, report)
    except Unsupported as exc:
        report.unsupported(exc.code, exc.where, exc.message)
    except RecursionError:
        report.unsupported("schema_too_deep", "", "input nests too deeply for the supported subset")
    return finish(report, args.expect, args.accept, args.report, out)


if __name__ == "__main__":
    sys.exit(main())
