"""Count hand-written build glue: original contract examples vs the library.

  python3 -B scripts/next-stdlib/glue.py [--json]

"Glue" is code whose only job is wiring producers to consumers: BUILD and
.bzl files plus bespoke generator or orchestration scripts. Application code
and consumer assertions are not counted. Lines are non-blank and not
comment-only. One-string-per-line source lists (`"app/x.py",`) are not
counted on either side: BUILD files have no glob, and listing sources is not
wiring. The vendored library is a shared, one-time cost reported separately
(the adopter does not write it).
"""

import json
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent.parent
EX = ROOT / "examples"
LIB = ROOT / "stdlib" / "contracts"

# (pattern, original example, original glue files, replacement, replacement glue files, status)
PAIRS = [
    ("PostgreSQL -> typed bindings + fresh/upgrade databases",
     "contracts-database", ["BUILD.anneal", "tools/gen_bindings.py", "db/migrate.sh"],
     "standard-contracts/postgres", ["db/BUILD.anneal", "billing/BUILD.anneal", "dashboard/BUILD.anneal", "tools/BUILD.anneal"],
     "running; adds TypeScript bindings and a second consumer"),
    ("OpenAPI -> npm TypeScript consumers",
     "contracts-openapi", ["sources/BUILD.anneal", "overlay/backend/BUILD", "overlay/frontend/BUILD"],
     "standard-contracts/openapi-npm", ["api/BUILD.anneal", "web/BUILD.anneal", "admin/BUILD.anneal", "pyclient/BUILD.anneal", "tools/BUILD.anneal"],
     "running; adds a compatibility gate and two more consumers"),
    ("Rust (ts-rs) -> TypeScript consumers",
     "contracts-tauri", ["macros.bzl", "src-tauri/BUILD.anneal", "web/BUILD.anneal"],
     "standard-contracts/rust-ts", ["core/BUILD.anneal", "web/BUILD.anneal", "desktop/BUILD.anneal", "tools/BUILD.anneal"],
     "running; two consumers"),
    ("Helm render -> deployment contract",
     "contracts-deploy", ["checks/summarize.py"], None, [],
     "helper replaced by k8s_contract (analysis-tested only)"),
    ("Rust cdylib -> Python extension package",
     "contracts-native", ["stage_extension.py"], None, [],
     "helper replaced by python_extension (analysis-tested only)"),
    ("Protobuf -> generated code",
     "contracts-protobuf", ["protobuf.bzl"], None, [],
     "macro replaced by protoc (analysis-tested only)"),
]

SOURCE_ENTRY = re.compile(r'^"[^"]*",?$')
COMMENT = ("#", "//", "--", "/*", "*", '"""')


def code_lines(path):
    n, in_doc = 0, False
    for line in path.read_text(encoding="utf-8").splitlines():
        s = line.strip()
        if path.suffix in (".py", ".bzl", ".anneal", "") and s.startswith('"""'):
            if not (len(s) > 3 and s.endswith('"""')):
                in_doc = not in_doc
            continue
        if in_doc or not s or s.startswith(COMMENT) or SOURCE_ENTRY.match(s):
            continue
        n += 1
    return n


def count(base, files):
    return {f: code_lines(base / f) for f in files}


def main(argv):
    rows = []
    for pattern, orig, ofiles, new, nfiles, status in PAIRS:
        o = count(EX / orig, ofiles)
        n = count(EX / new, nfiles) if new else {}
        rows.append({"pattern": pattern, "original": orig, "original_glue": o, "original_total": sum(o.values()),
                     "replacement": new, "replacement_glue": n, "replacement_total": sum(n.values()),
                     "status": status})
    lib = {p.relative_to(LIB).as_posix(): code_lines(p) for p in sorted(LIB.rglob("*"))
           if p.is_file() and p.suffix in (".bzl", ".py", ".mjs", ".sh", ".anneal")}
    report = {"pairs": rows, "library_total": sum(lib.values()), "library": lib}
    if "--json" in argv:
        print(json.dumps(report, indent=2))
        return 0
    print("| pattern | original glue (lines) | with library (lines) | status |")
    print("|---|---|---|---|")
    for r in rows:
        new = f"{r['replacement_total']} ({r['replacement']})" if r["replacement"] else "-"
        print(f"| {r['pattern']} | {r['original_total']} ({r['original']}) | {new} | {r['status']} |")
    print(f"\nShared library (vendored once): {report['library_total']} code lines")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
