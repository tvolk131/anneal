#!/usr/bin/env python3
"""Additive, reviewed, zero-shortcut overlays closing feasible coverage gaps discovered by mutations.

Every overlay strictly lives under scripts/outcome-mutations/, uses ONLY real upstream
checks/tests/compilers (no `--strict` flags, no mutation-marker grep shortcuts), and
can be audited programmatically via `audit_overlays_no_shortcuts()`.
"""

from __future__ import annotations

import re
from pathlib import Path
from typing import Any

FORBIDDEN_SHORTCUT_PATTERNS: tuple[tuple[str, re.Pattern[str]], ...] = (
    ("blanket_strict_flag", re.compile(r"(?<![\w-])--strict(?![\w-])")),
    (
        "mutation_marker_grep",
        re.compile(r"MUTATED|BROKEN|curated_|0\.0\.0-mutated|NEVER_TRUE|FAULT:"),
    ),
)

# Additive BUILD.anneal snippets per repo (strictly real upstream checks, zero new external downloads).
OVERLAY_BUILD_APPENDS: dict[str, dict[str, Any]] = {
    "semver": {
        "description": "Add upstream CI Cargo serde feature target (--features serde) to verify src/serde.rs.",
        "dest": "BUILD.anneal",
        "content": '''
cargo_workspace(
    name = "semver-serde",
    features = ["serde"],
)
''',
    },
    "cjson": {
        "description": "Add all 14 missing upstream Unity test suites for cJSON.c and cJSON_Utils.c (JSON Pointer/Patch/Merge).",
        "dest": "BUILD.anneal",
        "dynamic_dirs": {"__CJSON_PATCH_DATA__": "tests/json-patch-tests"},
        "content": '''
CJSON_EXTENDED_SRCS = [
    "cJSON.c",
    "cJSON.h",
    "cJSON_Utils.c",
    "cJSON_Utils.h",
    "tests/common.h",
    "tests/unity/examples/unity_config.h",
    "tests/unity/src/unity.c",
    "tests/unity/src/unity.h",
    "tests/unity/src/unity_internals.h",
    "tests/parse_object.c",
    "tests/parse_array.c",
    "tests/parse_value.c",
    "tests/parse_hex4.c",
    "tests/parse_with_opts.c",
    "tests/print_array.c",
    "tests/print_number.c",
    "tests/print_string.c",
    "tests/print_value.c",
    "tests/cjson_add.c",
    "tests/misc_tests.c",
    "tests/json_patch_tests.c",
    "tests/misc_utils_tests.c",
    "tests/old_utils_tests.c",
] + __CJSON_PATCH_DATA__

command_test(
    name = "cjson_extended_and_utils_tests",
    srcs = CJSON_EXTENDED_SRCS,
    toolchains = ["rust", "posix-runtime"],
    cmd = """set -u
mkdir -p "$TMPDIR/bin"
cc -O2 -I. -Itests/unity/src -c tests/unity/src/unity.c -o "$TMPDIR/bin/unity.o" || exit 2
echo "TAP version 13"
echo "1..14"
FAIL=0
idx=0
for t in parse_object parse_array parse_value parse_hex4 parse_with_opts print_array print_number print_string print_value cjson_add misc_tests; do
  idx=$((idx + 1))
  if cc -O2 -I. -Itests/unity/src "$TMPDIR/bin/unity.o" "tests/${t}.c" -lm -o "$TMPDIR/bin/${t}" && "$TMPDIR/bin/${t}" >/dev/null 2>&1; then
    echo "ok ${idx} - cjson_${t}"
  else
    echo "not ok ${idx} - cjson_${t}"
    FAIL=1
  fi
done
for t in json_patch_tests misc_utils_tests old_utils_tests; do
  idx=$((idx + 1))
  if cc -O2 -I. -Itests/unity/src "$TMPDIR/bin/unity.o" cJSON_Utils.c "tests/${t}.c" -lm -o "$TMPDIR/bin/${t}" && (if [ "${t}" = "json_patch_tests" ]; then cd tests && "$TMPDIR/bin/${t}"; else "$TMPDIR/bin/${t}"; fi) >/dev/null 2>&1; then
    echo "ok ${idx} - cjson_utils_${t}"
  else
    echo "not ok ${idx} - cjson_utils_${t}"
    FAIL=1
  fi
done
exit "$FAIL"
""",
)
''',
    },
    "lz4": {
        "description": "Add deterministic upstream tests/frametest.c (-v -s1 -i3) and lz4 CLI high-compression (-9) roundtrip test.",
        "dest": "BUILD.anneal",
        "content": '''
command_test(
    name = "upstream_frametest_and_hc",
    srcs = LZ4_LIB_SRCS + [
        "programs/platform.h",
        "programs/util.h",
        "programs/timefn.h",
        "programs/timefn.c",
        "tests/frametest.c",
        "README.md",
    ],
    deps = {"//:lz4_cli": "bin/lz4"},
    toolchains = ["rust", "posix-runtime", "python"],
    cmd = """set -u
mkdir -p "$TMPDIR/bin"
cp bin/lz4 "$TMPDIR/bin/lz4" && chmod 755 "$TMPDIR/bin/lz4"
echo "TAP version 13"
echo "1..3"
FAIL=0
if cc -O2 -Ilib -Iprograms -DXXH_NAMESPACE=LZ4_ lib/lz4.c lib/lz4hc.c lib/lz4frame.c lib/xxhash.c tests/frametest.c -o "$TMPDIR/bin/frametest"; then
  echo "ok 1 - compile_frametest"
  if "$TMPDIR/bin/frametest" -v -s1 -i3 >/dev/null 2>&1; then
    echo "ok 2 - run_frametest_s1_i3"
  else
    echo "not ok 2 - run_frametest_s1_i3"
    FAIL=1
  fi
else
  echo "not ok 1 - compile_frametest"
  echo "not ok 2 - run_frametest_s1_i3"
  FAIL=1
fi
python3 - << 'PYEOF'
import os, subprocess, sys
from pathlib import Path
lz4 = str(Path(os.environ["TMPDIR"]) / "bin" / "lz4")
raw = Path("README.md").read_bytes()
c = subprocess.run([lz4, "-9", "-q", "-c", "README.md"], capture_output=True)
d = subprocess.run([lz4, "-d", "-q", "-c"], input=c.stdout, capture_output=True)
sys.exit(0 if (c.returncode == 0 and d.returncode == 0 and d.stdout == raw) else 1)
PYEOF
if [ $? -eq 0 ]; then
  echo "ok 3 - cli_hc_level9_roundtrip"
else
  echo "not ok 3 - cli_hc_level9_roundtrip"
  FAIL=1
fi
exit "$FAIL"
""",
)
''',
    },
    "xxhash": {
        "description": "Add upstream XXH128 (-H2) + non-empty streaming vectors, XSUM_sanityCheck, and tests/collisions/main.c.",
        "dest": "BUILD.anneal",
        "content": '''
command_test(
    name = "xxhash_extended_sanity_and_collisions",
    srcs = XXH_SRCS + [
        "tests/collisions/main.c",
        "tests/collisions/hashes.h",
        "tests/collisions/pool.c",
        "tests/collisions/pool.h",
        "tests/collisions/threading.c",
        "tests/collisions/threading.h",
        "tests/collisions/sort.cc",
        "tests/collisions/sort.hh",
        "tests/collisions/allcodecs/dummy.c",
        "tests/collisions/allcodecs/dummy.h",
        "README.md",
    ],
    deps = {"//:xxhsum_cli": "bin/xxhsum"},
    toolchains = ["rust", "posix-runtime", "python"],
    cmd = """set -u
mkdir -p "$TMPDIR/bin" "$TMPDIR/obj"
cp bin/xxhsum "$TMPDIR/bin/xxhsum" && chmod 755 "$TMPDIR/bin/xxhsum"
echo "TAP version 13"
echo "1..4"
FAIL=0
if "$TMPDIR/bin/xxhsum" -H2 < /dev/null | grep -q "99aa06d3014798d86001c324468d497f"; then
  echo "ok 1 - xxh128_empty_vector"
else
  echo "not ok 1 - xxh128_empty_vector"
  FAIL=1
fi
python3 - << 'PYEOF'
import os, subprocess, sys
from pathlib import Path
exe = str(Path(os.environ["TMPDIR"]) / "bin" / "xxhsum")
ok = True
for flag in ("-H1", "-H2", "-H3"):
    p = subprocess.run([exe, flag, "README.md"], capture_output=True)
    ck = subprocess.run([exe, "-c"], input=p.stdout, capture_output=True)
    if p.returncode != 0 or ck.returncode != 0:
        ok = False
sys.exit(0 if ok else 1)
PYEOF
if [ $? -eq 0 ]; then
  echo "ok 2 - xxhsum_nonempty_check_H1_H2_H3"
else
  echo "not ok 2 - xxhsum_nonempty_check_H1_H2_H3"
  FAIL=1
fi
if "$TMPDIR/bin/xxhsum" -b1 -i0 >/dev/null 2>&1; then
  echo "ok 3 - upstream_xsum_sanity_check"
else
  echo "not ok 3 - upstream_xsum_sanity_check"
  FAIL=1
fi
CXXLIB="-lstdc++"
if [ "$(uname -s)" = Darwin ]; then CXXLIB="-lc++"; fi
CFLAGS="-O2 -std=c11 -Itests/collisions -I. -Itests/collisions/allcodecs"
CXXFLAGS="-O2 -std=c++11 -Itests/collisions -I. -Itests/collisions/allcodecs"
if cc $CFLAGS -c tests/collisions/main.c -o "$TMPDIR/obj/main.o" \
  && cc $CFLAGS -c tests/collisions/pool.c -o "$TMPDIR/obj/pool.o" \
  && cc $CFLAGS -c tests/collisions/threading.c -o "$TMPDIR/obj/threading.o" \
  && cc $CFLAGS -c tests/collisions/allcodecs/dummy.c -o "$TMPDIR/obj/dummy.o" \
  && cc -x c++ $CXXFLAGS -c tests/collisions/sort.cc -o "$TMPDIR/obj/sort.o" \
  && cc "$TMPDIR/obj/main.o" "$TMPDIR/obj/pool.o" "$TMPDIR/obj/threading.o" "$TMPDIR/obj/dummy.o" "$TMPDIR/obj/sort.o" "$CXXLIB" -pthread -o "$TMPDIR/bin/collisionsTest" \
  && "$TMPDIR/bin/collisionsTest" --nbh=100000 >/dev/null 2>&1; then
  echo "ok 4 - upstream_collisions_test"
else
  echo "not ok 4 - upstream_collisions_test"
  FAIL=1
fi
exit "$FAIL"
""",
)
''',
    },
    "inih": {
        "description": "Add upstream C flag-matrix baselines (stop_on_first_error, handler_lineno, heap, allow_no_value) and C++ INIReader golden tests.",
        "dest": "BUILD.anneal",
        "content": '''
command_test(
    name = "inih_extended_and_cpp_tests",
    srcs = [
        "ini.c",
        "ini.h",
        "cpp/INIReader.cpp",
        "cpp/INIReader.h",
        "tests/unittest.c",
        "tests/baseline_stop_on_first_error.txt",
        "tests/baseline_handler_lineno.txt",
        "tests/baseline_heap.txt",
        "tests/baseline_allow_no_value.txt",
        "tests/bad_comment.ini",
        "tests/bad_multi.ini",
        "tests/bad_section.ini",
        "tests/bom.ini",
        "tests/duplicate_sections.ini",
        "tests/long_line.ini",
        "tests/long_section.ini",
        "tests/multi_line.ini",
        "tests/name_only_after_error.ini",
        "tests/no_value.ini",
        "tests/normal.ini",
        "tests/user_error.ini",
        "examples/INIReaderExample.cpp",
        "examples/INIReaderExampleErrors.cpp",
        "examples/test.ini",
        "examples/cpptest.txt",
        "examples/cpptesterrors.txt",
    ],
    toolchains = ["rust", "posix-runtime", "python"],
    cmd = """set -u
mkdir -p "$TMPDIR/bin"
cc -O2 -I. -DINI_STOP_ON_FIRST_ERROR=1 ini.c tests/unittest.c -o "$TMPDIR/bin/stop" || exit 2
cc -O2 -I. -DINI_HANDLER_LINENO=1 ini.c tests/unittest.c -o "$TMPDIR/bin/lineno" || exit 2
cc -O2 -I. -DINI_USE_STACK=0 ini.c tests/unittest.c -o "$TMPDIR/bin/heap" || exit 2
cc -O2 -I. -DINI_ALLOW_NO_VALUE=1 ini.c tests/unittest.c -o "$TMPDIR/bin/noval" || exit 2
c++ -O2 -I. -Icpp ini.c cpp/INIReader.cpp examples/INIReaderExample.cpp -o "$TMPDIR/bin/cpp_example" || exit 2
c++ -O2 -I. -Icpp ini.c cpp/INIReader.cpp examples/INIReaderExampleErrors.cpp -o "$TMPDIR/bin/cpp_errors" || exit 2
python3 - << 'PYEOF'
import os, subprocess, sys
from pathlib import Path
td = Path(os.environ["TMPDIR"]) / "bin"
cases = [
    ("stop", "tests", "tests/baseline_stop_on_first_error.txt"),
    ("lineno", "tests", "tests/baseline_handler_lineno.txt"),
    ("heap", "tests", "tests/baseline_heap.txt"),
    ("noval", "tests", "tests/baseline_allow_no_value.txt"),
    ("cpp_example", "examples", "examples/cpptest.txt"),
    ("cpp_errors", "examples", "examples/cpptesterrors.txt"),
]
print("TAP version 13")
print(f"1..{len(cases)}")
failed = 0
for idx, (exe, cwd, base) in enumerate(cases, 1):
    p = subprocess.run([str(td / exe)], cwd=cwd, capture_output=True, text=True)
    ok = p.returncode == 0 and p.stdout == Path(base).read_text(encoding="utf-8")
    print(f"{'ok' if ok else 'not ok'} {idx} - {exe}")
    if not ok:
        failed += 1
sys.exit(1 if failed else 0)
PYEOF
""",
)
''',
    },
    "jsmn": {
        "description": "Add upstream -DJSMN_PARENT_LINKS and -DJSMN_STRICT -DJSMN_PARENT_LINKS compile/test matrix modes.",
        "dest": "BUILD.anneal",
        "content": r'''
command_test(
    name = "jsmn_parent_links_tests",
    srcs = ["jsmn.h", "test/tests.c", "test/test.h", "test/testutil.h"],
    toolchains = ["rust", "posix-runtime", "python"],
    cmd = """set -u
mkdir -p "$TMPDIR/bin"
cc -O2 -I. -DJSMN_PARENT_LINKS test/tests.c -o "$TMPDIR/bin/jsmn_parent" || exit 2
cc -O2 -I. -DJSMN_STRICT -DJSMN_PARENT_LINKS test/tests.c -o "$TMPDIR/bin/jsmn_strict_parent" || exit 2
python3 - << 'PYEOF'
import os, re, subprocess, sys
from pathlib import Path
td = Path(os.environ["TMPDIR"]) / "bin"
events = []
overall_ok = True
for mode in ("jsmn_parent", "jsmn_strict_parent"):
    p = subprocess.run([str(td / mode)], capture_output=True, text=True)
    out = p.stdout + p.stderr
    mp = re.search(r"PASSED:\s*(\d+)", out)
    mf = re.search(r"FAILED:\s*(\d+)", out)
    passed = int(mp.group(1)) if mp else 0
    failed = int(mf.group(1)) if mf else (0 if p.returncode == 0 else 1)
    for i in range(1, passed + 1):
        events.append(("ok", f"{mode}_pass_{i}"))
    for j in range(1, failed + 1):
        events.append(("not ok", f"{mode}_fail_{j}"))
    if p.returncode != 0 or failed > 0:
        overall_ok = False
print("TAP version 13")
print(f"1..{len(events)}")
for idx, (st, nm) in enumerate(events, 1):
    print(f"{st} {idx} - {nm}")
sys.exit(0 if overall_ok else 1)
PYEOF
""",
)
''',
    },
    "tomli": {
        "description": "Add official upstream tests.test_data TOML 1.1 specification conformance suite (900+ valid/invalid fixtures).",
        "dest": "BUILD.anneal",
        "dynamic_dirs": {"__TOMLI_DATA_FILES__": "tests/data"},
        "content": '''
command_test(
    name = "tomli_spec_data_tests",
    srcs = TOMLI_LIB + [
        "tests/__init__.py",
        "tests/burntsushi.py",
        "tests/test_data.py",
    ] + __TOMLI_DATA_FILES__,
    toolchains = ["python", "posix-runtime"],
    cmd = """python3 - << 'PYEOF'
import sys, unittest
sys.path.insert(0, "src")
suite = unittest.defaultTestLoader.loadTestsFromNames(["tests.test_data"])
res = unittest.TestResult()
events = []
class Tap(unittest.TestResult):
    def addSuccess(self, t):
        super().addSuccess(t); events.append(("ok", t.id(), ""))
    def addFailure(self, t, e):
        super().addFailure(t, e); events.append(("not ok", t.id(), str(e[1]).splitlines()[0] if e[1] else "fail"))
    def addError(self, t, e):
        super().addError(t, e); events.append(("not ok", t.id(), str(e[1]).splitlines()[0] if e[1] else "err"))
    def addSkip(self, t, r):
        super().addSkip(t, r); events.append(("ok", t.id(), f"# SKIP {r}"))
tr = Tap()
suite.run(tr)
print("TAP version 13")
print(f"1..{len(events)}")
for i, (st, nm, note) in enumerate(events, 1):
    print(f"{st} {i} - {nm}" + (f" {note}" if note else ""))
sys.exit(0 if tr.wasSuccessful() else 1)
PYEOF
""",
)
''',
    },
    "jmespath": {
        "description": "Add official upstream tests/compliance/*.json JMESPath conformance suite via stdlib runner.",
        "dest": "BUILD.anneal",
        "dynamic_dirs": {"__JMESPATH_COMPLIANCE_FILES__": "tests/compliance"},
        "content": '''
command_test(
    name = "jmespath_compliance_tests",
    srcs = JMESPATH_LIB + __JMESPATH_COMPLIANCE_FILES__,
    toolchains = ["python", "posix-runtime"],
    cmd = """python3 - << 'PYEOF'
import glob, json, os, sys
sys.path.insert(0, ".")
import jmespath
from jmespath.exceptions import JMESPathError
files = [p for p in sorted(glob.glob("tests/compliance/*.json")) if os.path.basename(p) != "benchmarks.json"]
print("TAP version 13")
print(f"1..{len(files)}")
failed = 0
for idx, path in enumerate(files, 1):
    name = os.path.basename(path)
    ok = True
    err_msg = ""
    try:
        with open(path, "r", encoding="utf-8") as fh:
            groups = json.load(fh)
        for group in groups:
            given = group["given"]
            for case in group["cases"]:
                expr = case["expression"]
                if "error" in case:
                    try:
                        jmespath.search(expr, given)
                        ok = False
                        err_msg = f"expected error for {expr}"
                        break
                    except (JMESPathError, ValueError):
                        continue
                else:
                    actual = jmespath.search(expr, given)
                    if actual != case["result"]:
                        ok = False
                        err_msg = f"{expr} mismatch"
                        break
            if not ok:
                break
    except Exception as exc:
        ok = False
        err_msg = str(exc)
    print(f"{'ok' if ok else 'not ok'} {idx} - compliance_{name}" + (f" # {err_msg}" if err_msg else ""))
    if not ok:
        failed += 1
sys.exit(1 if failed else 0)
PYEOF
""",
)
''',
    },
}


def audit_overlays_no_shortcuts() -> list[str]:
    """Verify zero overlays use blanket `--strict` or mutation-marker grep shortcuts."""
    violations: list[str] = []
    for repo_id, spec in sorted(OVERLAY_BUILD_APPENDS.items()):
        text = spec["content"]
        for label, pat in FORBIDDEN_SHORTCUT_PATTERNS:
            if pat.search(text):
                violations.append(f"{repo_id}: matched forbidden pattern {label}")
    return violations


def has_overlay(repo_id: str) -> bool:
    return repo_id in OVERLAY_BUILD_APPENDS


def apply_overlay(repo_id: str, checkout_dir: Path) -> list[str]:
    """Apply an additive overlay to `checkout_dir`. Returns touched relative paths."""
    spec = OVERLAY_BUILD_APPENDS.get(repo_id)
    if spec is None:
        return []
    dest_rel = spec["dest"]
    dest_path = (checkout_dir / dest_rel).resolve()
    root_res = checkout_dir.resolve()
    if root_res not in dest_path.parents:
        raise ValueError(f"Overlay destination escapes checkout: {dest_rel}")
    if not dest_path.is_file():
        raise FileNotFoundError(f"Cannot append overlay to missing file: {dest_path}")
    existing = dest_path.read_text(encoding="utf-8")
    snippet = spec["content"]
    for placeholder, rel_dir in (spec.get("dynamic_dirs") or {}).items():
        base = checkout_dir / rel_dir
        files = sorted(
            p.relative_to(checkout_dir).as_posix()
            for p in base.rglob("*")
            if p.is_file()
        )
        list_literal = "[\n" + "".join(f'        "{f}",\n' for f in files) + "    ]"
        snippet = snippet.replace(placeholder, list_literal)
    if snippet.strip() not in existing:
        sep = "" if existing.endswith("\n") else "\n"
        dest_path.write_text(existing + sep + snippet, encoding="utf-8")
    return [dest_rel]
