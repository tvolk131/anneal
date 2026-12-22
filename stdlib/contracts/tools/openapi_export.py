"""Export an OpenAPI document from importable Python code as canonical JSON.

Usage: openapi_export.py --app module:attr [--path DIR] --out FILE [--drop POINTER]...

The attribute may be a dict, a function returning one, or an object with an
`openapi()` method (FastAPI, Litestar adapters). Runs with `python3 -I`, so
only `--path` is added to `sys.path`.
"""

import argparse
import functools
import importlib
import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from json_contract import canonical, project  # noqa: E402


def load(app, path):
    module, _, attr = app.partition(":")
    sys.path.insert(0, os.path.abspath(path))
    obj = functools.reduce(getattr, attr.split("."), importlib.import_module(module))
    if hasattr(obj, "openapi"):
        obj = obj.openapi()
    elif callable(obj):
        obj = obj()
    if not isinstance(obj, dict):
        raise SystemExit(f"openapi_export: {app} produced {type(obj).__name__}, not a dict")
    for key in ("openapi", "paths"):
        if key not in obj:
            raise SystemExit(f"openapi_export: {app} has no top-level {key!r}; is it an OpenAPI document?")
    return obj


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--app", required=True)
    ap.add_argument("--path", default=".")
    ap.add_argument("--out", required=True)
    ap.add_argument("--drop", action="append", default=[])
    args = ap.parse_args(argv)
    doc = project(load(args.app, args.path), [], args.drop)
    with open(args.out, "w", encoding="utf-8") as f:
        f.write(canonical(doc))


if __name__ == "__main__":
    sys.exit(main())
