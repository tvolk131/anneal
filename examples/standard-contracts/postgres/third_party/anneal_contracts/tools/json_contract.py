"""Write a canonical JSON projection of a document.

Usage: json_contract.py IN OUT [--keep POINTER]... [--drop POINTER]...

Keys are sorted and formatting is fixed, so producers that only reorder or
reformat yield identical bytes. `--keep` retains only the given RFC 6901 JSON
Pointers (a missing pointer is an error); `--drop` removes pointers (missing
ones are ignored).
"""

import argparse
import json
import sys


def parse_pointer(pointer):
    if pointer == "":
        return []
    if not pointer.startswith("/"):
        raise SystemExit(f"json_contract: invalid JSON Pointer {pointer!r}")
    return [p.replace("~1", "/").replace("~0", "~") for p in pointer[1:].split("/")]


def step(node, token, pointer):
    if isinstance(node, dict):
        if token not in node:
            raise KeyError(pointer)
        return node[token]
    if isinstance(node, list) and token.isdigit() and int(token) < len(node):
        return node[int(token)]
    raise KeyError(pointer)


def get(doc, pointer):
    node = doc
    for token in parse_pointer(pointer):
        node = step(node, token, pointer)
    return node


def put(target, tokens, value):
    node = target
    for token in tokens[:-1]:
        node = node.setdefault(token, {})
    node[tokens[-1]] = value


def project(doc, keep, drop):
    if keep:
        out = {}
        for pointer in keep:
            tokens = parse_pointer(pointer)
            try:
                value = get(doc, pointer)
            except KeyError:
                raise SystemExit(f"json_contract: --keep {pointer} not found in input")
            if not tokens:
                out = value
            else:
                put(out, tokens, value)
        doc = out
    for pointer in drop:
        tokens = parse_pointer(pointer)
        if not tokens:
            raise SystemExit("json_contract: cannot drop the whole document")
        try:
            parent = get(doc, "/" + "/".join(t.replace("~", "~0").replace("/", "~1") for t in tokens[:-1])) if len(tokens) > 1 else doc
        except KeyError:
            continue
        last = tokens[-1]
        if isinstance(parent, dict):
            parent.pop(last, None)
        elif isinstance(parent, list) and last.isdigit() and int(last) < len(parent):
            del parent[int(last)]
    return doc


def canonical(doc):
    return json.dumps(doc, sort_keys=True, indent=2, ensure_ascii=False) + "\n"


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("input")
    ap.add_argument("output")
    ap.add_argument("--keep", action="append", default=[])
    ap.add_argument("--drop", action="append", default=[])
    args = ap.parse_args(argv)
    with open(args.input, encoding="utf-8") as f:
        doc = json.load(f)
    with open(args.output, "w", encoding="utf-8") as f:
        f.write(canonical(project(doc, args.keep, args.drop)))


if __name__ == "__main__":
    sys.exit(main())
