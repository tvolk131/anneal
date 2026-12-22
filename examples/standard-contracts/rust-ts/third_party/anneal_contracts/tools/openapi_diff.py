"""Fail when an OpenAPI document breaks clients generated from a released baseline.

Usage: openapi_diff.py BASELINE CURRENT [--allow FINDING]...

Breaking (exit 1): removed operations, success responses, parameters,
request media types or response properties; newly required parameters,
request bodies or request properties; changed types; response fields that
became optional or nullable; request enums that lost values and response
enums that gained values. Additions that old clients ignore are listed as
compatible. `--allow` accepts a finding id printed by a failing run.
"""

import argparse
import json
import sys

METHODS = ("get", "put", "post", "delete", "options", "head", "patch", "trace")


class Diff:
    def __init__(self, base, cur):
        self.base_doc, self.cur_doc = base, cur
        self.breaking, self.compatible = [], []
        self.seen = set()

    def brk(self, kind, where, message):
        self.breaking.append((f"{kind}:{where}", message))

    def ok(self, message):
        self.compatible.append(message)

    # --- schema helpers ----------------------------------------------------
    def resolve(self, doc, schema):
        hops = 0
        while isinstance(schema, dict) and "$ref" in schema:
            ref = schema["$ref"]
            if not ref.startswith("#/") or hops > 64:
                return schema
            node = doc
            for part in ref[2:].split("/"):
                node = node.get(part.replace("~1", "/").replace("~0", "~"), {}) if isinstance(node, dict) else {}
            schema, hops = node, hops + 1
        return schema if isinstance(schema, dict) else {}

    def flatten(self, doc, schema):
        """Resolve refs, fold allOf, and peel `anyOf: [X, null]` into (X, nullable)."""
        schema = dict(self.resolve(doc, schema))
        nullable = bool(schema.pop("nullable", False))
        for key in ("anyOf", "oneOf"):
            variants = schema.get(key)
            if isinstance(variants, list):
                real = [v for v in variants if self.resolve(doc, v).get("type") != "null"]
                if len(real) < len(variants):
                    nullable = True
                if len(real) == 1:
                    schema.pop(key)
                    inner, inner_null = self.flatten(doc, real[0])
                    schema = {**inner, **{k: v for k, v in schema.items() if k not in inner}}
                    nullable = nullable or inner_null
        if isinstance(schema.get("allOf"), list):
            merged = {k: v for k, v in schema.items() if k != "allOf"}
            props, required = dict(merged.get("properties", {})), list(merged.get("required", []))
            for part in schema["allOf"]:
                inner, _ = self.flatten(doc, part)
                props.update(inner.get("properties", {}))
                required += inner.get("required", [])
                for k, v in inner.items():
                    merged.setdefault(k, v)
            if props:
                merged["properties"], merged["required"] = props, sorted(set(required))
            schema = merged
        types = schema.get("type")
        if isinstance(types, list):
            if "null" in types:
                nullable = True
            types = [t for t in types if t != "null"]
            schema["type"] = types[0] if len(types) == 1 else sorted(types)
        return schema, nullable

    def schema(self, base, cur, where, direction):
        key = (id(base), id(cur), direction)
        if key in self.seen:
            return
        self.seen.add(key)
        b, b_null = self.flatten(self.base_doc, base)
        c, c_null = self.flatten(self.cur_doc, cur)
        bt, ct = b.get("type"), c.get("type")
        if bt and ct and bt != ct and not (bt == "integer" and ct == "number" and direction == "request"):
            self.brk("type-changed", where, f"type {bt} -> {ct}")
            return
        if direction == "response" and c_null and not b_null:
            self.brk("response-nullable", where, "response value may now be null")
        if direction == "request" and b_null and not c_null:
            self.brk("request-not-nullable", where, "request value may no longer be null")
        be, ce = b.get("enum"), c.get("enum")
        if isinstance(be, list) and isinstance(ce, list):
            if direction == "response" and [v for v in ce if v not in be]:
                self.brk("response-enum-widened", where, f"new values {[v for v in ce if v not in be]}")
            if direction == "request" and [v for v in be if v not in ce]:
                self.brk("request-enum-narrowed", where, f"removed values {[v for v in be if v not in ce]}")
        bp, cp = b.get("properties", {}), c.get("properties", {})
        breq, creq = set(b.get("required", [])), set(c.get("required", []))
        for prop in sorted(bp):
            here = f"{where}.{prop}"
            if prop not in cp:
                kind = "response-property-removed" if direction == "response" else "request-property-removed"
                self.brk(kind, here, "property removed")
                continue
            if direction == "response" and prop in breq and prop not in creq:
                self.brk("response-property-optional", here, "property is no longer required")
            self.schema(bp[prop], cp[prop], here, direction)
        for prop in sorted(set(cp) - set(bp)):
            here = f"{where}.{prop}"
            if direction == "request" and prop in creq:
                self.brk("request-property-required", here, "new required property")
            else:
                self.ok(f"{here}: new {direction} property")
        if direction == "request":
            for prop in sorted((creq - breq) & set(bp)):
                self.brk("request-property-required", f"{where}.{prop}", "property became required")
        if "items" in b and "items" in c:
            self.schema(b["items"], c["items"], where + "[]", direction)

    # --- operations ----------------------------------------------------------
    def params(self, doc, path_item, op):
        out = {}
        for p in list(path_item.get("parameters", [])) + list(op.get("parameters", [])):
            p = self.resolve(doc, p)
            out[(p.get("in"), p.get("name"))] = p
        return out

    def content(self, doc, node):
        node = self.resolve(doc, node or {})
        return node, node.get("content", {}) or {}

    def run(self):
        bpaths, cpaths = self.base_doc.get("paths", {}), self.cur_doc.get("paths", {})
        for path in sorted(bpaths):
            for method in METHODS:
                if method not in bpaths[path]:
                    continue
                op_id = f"{method.upper()} {path}"
                if method not in cpaths.get(path, {}):
                    self.brk("operation-removed", op_id, "operation removed")
                    continue
                self.operation(op_id, bpaths[path], bpaths[path][method], cpaths[path], cpaths[path][method])
        for path in sorted(cpaths):
            for method in METHODS:
                if method in cpaths[path] and method not in bpaths.get(path, {}):
                    self.ok(f"{method.upper()} {path}: new operation")

    def operation(self, op_id, bitem, bop, citem, cop):
        bparams, cparams = self.params(self.base_doc, bitem, bop), self.params(self.cur_doc, citem, cop)
        for key in sorted(bparams, key=str):
            where = f"{op_id} {key[0]}:{key[1]}"
            if key not in cparams:
                self.brk("parameter-removed", where, "parameter removed")
                continue
            if cparams[key].get("required") and not bparams[key].get("required"):
                self.brk("parameter-required", where, "parameter became required")
            self.schema(bparams[key].get("schema", {}), cparams[key].get("schema", {}), where, "request")
        for key in sorted(set(cparams) - set(bparams), key=str):
            where = f"{op_id} {key[0]}:{key[1]}"
            if cparams[key].get("required"):
                self.brk("parameter-required", where, "new required parameter")
            else:
                self.ok(f"{where}: new optional parameter")
        bbody, bmedia = self.content(self.base_doc, bop.get("requestBody"))
        cbody, cmedia = self.content(self.cur_doc, cop.get("requestBody"))
        if cbody.get("required") and not bbody.get("required"):
            self.brk("request-body-required", op_id, "request body became required")
        for media in sorted(bmedia):
            if media not in cmedia:
                self.brk("request-media-removed", f"{op_id} {media}", "request media type removed")
            else:
                self.schema(bmedia[media].get("schema", {}), cmedia[media].get("schema", {}), f"{op_id} body", "request")
        bresp, cresp = bop.get("responses", {}), cop.get("responses", {})
        for status in sorted(bresp):
            if not (str(status).startswith("2") or status == "default"):
                continue
            where = f"{op_id} {status}"
            if status not in cresp:
                self.brk("response-removed", where, "success response removed")
                continue
            _, bm = self.content(self.base_doc, bresp[status])
            _, cm = self.content(self.cur_doc, cresp[status])
            for media in sorted(bm):
                if media not in cm:
                    self.brk("response-media-removed", f"{where} {media}", "response media type removed")
                else:
                    self.schema(bm[media].get("schema", {}), cm[media].get("schema", {}), f"{where} body", "response")


def compare(base, cur):
    d = Diff(base, cur)
    d.run()
    return d.breaking, d.compatible


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("baseline")
    ap.add_argument("current")
    ap.add_argument("--allow", action="append", default=[])
    args = ap.parse_args(argv)
    with open(args.baseline, encoding="utf-8") as f:
        base = json.load(f)
    with open(args.current, encoding="utf-8") as f:
        cur = json.load(f)
    breaking, compatible = compare(base, cur)
    for message in compatible:
        print(f"ok compatible {message}")
    blocked = [(fid, msg) for fid, msg in breaking if fid not in args.allow]
    for fid, msg in breaking:
        state = "allowed" if fid in args.allow else "not ok BREAKING"
        print(f"{state} {fid}: {msg}")
    unused = sorted(set(args.allow) - {fid for fid, _ in breaking})
    for fid in unused:
        print(f"note: --allow {fid} matched nothing; remove it")
    print(f"openapi_diff: {len(blocked)} breaking, {len(compatible)} compatible")
    return 1 if blocked else 0


if __name__ == "__main__":
    sys.exit(main())
