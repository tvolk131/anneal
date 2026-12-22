#!/usr/bin/env python3
"""Live verification of the compatibility kits in examples/compatibility.

Copies the example into a private scratch directory, drops the kit from
stdlib/compatibility/ in as //compat, then walks break and repair scenarios.
Each scenario rewrites the consumer's current inputs from the committed
baseline, runs `anneal test --json` per target, and checks that every target
passes or fails for the intended diagnostic codes. A native oracle runs the
same engine directly on the same files and must agree with Anneal.

Run inside `nix develop` (or after `source target/field/nix-shell.sh`):

    python3 scripts/next-compatibility/run.py --anneal target/debug/anneal
"""
import argparse
import hashlib
import json
import os
import platform
import re
import shutil
import subprocess
import sys
import time
import tempfile
import urllib.request
import zipfile

ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", ".."))
EXAMPLE = os.path.join(ROOT, "examples", "compatibility")
KIT = os.path.join(ROOT, "stdlib", "compatibility")
SCRATCH = os.path.join(ROOT, "target", "next", "compatibility")
CAP_MIB = 650

PYLIB_PIN = ("https://files.pythonhosted.org/packages/88/95/608f665226bca68b736b79e457fded9a2a38c4f4379a4a7614303d9db3bc/protobuf-7.34.1-py3-none-any.whl",
             "bb3812cd53aefea2b028ef42bd780f5b96407247f20c6ef7c679807e9d188f11")
PROTOC_MAC_ARM = ("https://github.com/protocolbuffers/protobuf/releases/download/v34.1/protoc-34.1-osx-aarch_64.zip",
                  "2c7e92b8b578916937df132b3032e2e8e6c170862ecf7a8333094a6f3d03650c")
# Digests published on the protobuf v34.1 GitHub release.
COMPILERS = {
    ("Darwin", "arm64"): PROTOC_MAC_ARM,
    ("Darwin", "x86_64"): (PROTOC_MAC_ARM[0].replace("osx-aarch_64", "osx-x86_64"),
                           "ab124429c1f49951f03b6c0c0e911fec04e2c7c20de5c935e0cde7353bbd016c"),
    ("Linux", "aarch64"): (PROTOC_MAC_ARM[0].replace("osx-aarch_64", "linux-aarch_64"),
                           "31c5e9e3c7bf013cf41fb97765ee255c140024a6b175b6cc9b64beddd7c23ba7"),
    ("Linux", "x86_64"): (PROTOC_MAC_ARM[0].replace("osx-aarch_64", "linux-x86_64"),
                          "af27ea66cd26938fe48587804ca7d4817457a08350021a1c6e23a27ccc8c6904"),
}
# Read-only reuse of identical pinned downloads from the protobuf contract study.
DL_CACHES = [os.path.join(ROOT, "target", "contracts", "protobuf", "dl")]

TARGETS = ["//openapi:compat", "//openapi:v0_retired", "//jsonschema:compat", "//cli:compat", "//protobuf:compat"]

# ---- edits (file, old, new); every anchor must occur exactly once ----------

ITEM_DESC = '            "description": {"anyOf": [{"type": "string"}, {"type": "null"}]},\n            "quantity": {"type": "integer", "minimum": 0},\n'
OPENAPI_COMPATIBLE = [
    ("openapi/service.py", '            "tags": {"type": "array", "items": {"type": "string"}},\n        },\n    },\n    "ItemCreate"',
     '            "tags": {"type": "array", "items": {"type": "string"}},\n            "warehouse": {"type": "string"},\n        },\n    },\n    "ItemCreate"'),
    ("openapi/service.py", "def render(item):\n    return dict(item)",
     'def render(item):\n    out = dict(item)\n    out["warehouse"] = "main"\n    return out'),
    ("openapi/service.py", '"schema": {"type": "integer", "minimum": 1, "maximum": 100, "default": 20}},\n',
     '"schema": {"type": "integer", "minimum": 1, "maximum": 500, "default": 20}},\n'
     '                {"name": "q", "in": "query", "required": False, "schema": {"type": "string"}},\n'),
]
OPENAPI_COMMENT = [("openapi/service.py", "def openapi():\n", "# Comment-only edit: the generated document is unchanged.\ndef openapi():\n")]
OPENAPI_RENAME = [
    ("openapi/service.py", ITEM_DESC, ITEM_DESC.replace('"description"', '"details"')),
    ("openapi/service.py", 'out["warehouse"] = "main"\n', 'out["warehouse"] = "main"\n    out["details"] = out.pop("description")\n'),
]
OPENAPI_ALT = [
    ("openapi/service.py", '        "required": ["title"],\n', '        "required": ["title", "owner"],\n'),
    ("openapi/service.py", '            "title": {"type": "string", "minLength": 1, "maxLength": 255},\n',
     '            "title": {"type": "string", "minLength": 1, "maxLength": 255},\n            "owner": {"type": "string"},\n'),
    ("openapi/service.py", '    "/health": {\n',
     '    "/items/{item_id}/history": {\n        "get": {"operationId": "item_history", "parameters": [{"name": "item_id", "in": "path", '
     '"required": True, "schema": {"type": "integer"}}], "responses": {"200": {"description": "History", "content": '
     '{"application/json": {"schema": {"type": "array", "items": {"type": "string"}}}}}}},\n    },\n    "/health": {\n'),
]
OPENAPI_UNSUPPORTED = [("openapi/service.py", '"get": {"operationId": "health", ',
                        '"get": {"operationId": "health", "callbacks": {"ping": {}}, ')]

JSON_COMPATIBLE = [("jsonschema/order_created.schema.json", '"channel": {"enum": ["web", "store", "phone"]},',
                    '"channel": {"enum": ["web", "store", "phone"]},\n        "gift": {"type": "boolean"},')]
JSON_ENUM = [("jsonschema/order_created.schema.json", '"currency": {"enum": ["EUR", "USD"]},', '"currency": {"enum": ["EUR", "USD", "GBP"]},')]
JSON_ALT = [("jsonschema/order_created.schema.json", '"quantity": {"type": "integer", "minimum": 1}',
             '"quantity": {"type": "integer", "minimum": 1, "maximum": 3}')]
JSON_UNSUPPORTED = [("jsonschema/order_created.schema.json", '"required": ["sku", "quantity"],',
                     '"required": ["sku", "quantity"],\n      "dependentRequired": {"sku": ["quantity"]},')]

CLI_COMPATIBLE = [("cli/inv.py", '{"sku": "bulb", "title": "LED bulb", "qty": 40, "bin": "A3"}',
                   '{"sku": "bulb", "title": "LED bulb", "qty": 40, "bin": "A3", "reserved": 4}')]
CLI_COMMENT = [("cli/inv.py", "def main(argv):\n", "# Comment-only edit.\ndef main(argv):\n")]
CLI_RENAME = [("cli/inv.py", 'print(json.dumps({"items": rows, "count": len(rows)}, sort_keys=True))',
               'print(json.dumps({"items": [dict(r, quantity=r.pop("qty")) for r in rows], "count": len(rows)}, sort_keys=True))')]
CLI_ALT = [("cli/inv.py", "            return 3\n", "            return 1\n")]

PROTO_COMPATIBLE = [
    ("protobuf/orders.proto", "  Status status = 4;\n", "  Status status = 4;\n  string currency = 5;\n"),
    ("protobuf/orders.proto", "  STATUS_PAID = 2;\n", "  STATUS_PAID = 2;\n  STATUS_REFUNDED = 3;\n"),
    ("protobuf/orders.proto", "  rpc GetOrder(GetOrderRequest) returns (Order);\n",
     "  rpc GetOrder(GetOrderRequest) returns (Order);\n  rpc RefundOrder(GetOrderRequest) returns (Order);\n"),
]
PROTO_COMMENT = [("protobuf/orders.proto", "message Order {\n", "// Amounts are minor units.\nmessage Order {\n")]
PROTO_TYPE = [("protobuf/orders.proto", "  int64 amount_cents = 2;\n", "  string amount_cents = 2;\n")]
PROTO_RENUMBER = [("protobuf/orders.proto", "  repeated string skus = 3;\n", "  repeated string skus = 6;\n")]

COMPATIBLE = OPENAPI_COMPATIBLE + JSON_COMPATIBLE + CLI_COMPATIBLE + PROTO_COMPATIBLE
OK = {"result": "pass"}


def fails(*codes, status=None):
    return {"result": "fail", "codes": set(codes), "status": status}


SCENARIOS = [
    ("clean", [], {t: OK for t in TARGETS}),
    ("compatible", COMPATIBLE, {t: OK for t in TARGETS}),
    ("comment_only", COMPATIBLE + OPENAPI_COMMENT + CLI_COMMENT + PROTO_COMMENT, {t: OK for t in TARGETS}),
    ("breaking", COMPATIBLE + OPENAPI_RENAME + JSON_ENUM + CLI_RENAME + PROTO_TYPE, {
        "//openapi:compat": fails("openapi.response.property_removed", "openapi.live.property_missing"),
        # Expected-break test: the retired endpoint is still the expected cause,
        # but the rename is an extra, unintended cause, so it must fail.
        "//openapi:v0_retired": fails("openapi.response.property_removed", status="wrong_cause"),
        "//jsonschema:compat": fails("jsonschema.forward.enum_mismatch"),
        "//cli:compat": fails("cli.json_field_removed"),
        "//protobuf:compat": fails("protobuf.field_wire_type_changed", "protobuf.backward.wire_value_mismatch",
                                   "protobuf.forward.wire_value_mismatch"),
    }),
    ("breaking_alt", COMPATIBLE + OPENAPI_ALT + JSON_ALT + CLI_ALT + PROTO_RENUMBER, {
        "//openapi:compat": fails("openapi.request.missing_required"),
        # Re-adding the retired endpoint removes the expected cause.
        "//openapi:v0_retired": fails("openapi.request.missing_required", "compat.expected_break_missing", status="wrong_cause"),
        "//jsonschema:compat": fails("jsonschema.backward.above_maximum"),
        "//cli:compat": fails("cli.exit_changed"),
        "//protobuf:compat": fails("protobuf.field_removed_unreserved", "protobuf.backward.wire_value_lost",
                                   "protobuf.forward.wire_value_lost"),
    }),
    ("unsupported", COMPATIBLE + OPENAPI_UNSUPPORTED + JSON_UNSUPPORTED, {
        "//openapi:compat": fails("openapi.unsupported_feature", status="unsupported"),
        "//openapi:v0_retired": fails("openapi.unsupported_feature", status="unsupported"),
        "//jsonschema:compat": fails("jsonschema.unsupported_keyword", status="unsupported"),
        "//cli:compat": OK,
        "//protobuf:compat": OK,
    }),
    ("repair", COMPATIBLE, {t: OK for t in TARGETS}),
]


def apply_edits(ws, baseline, edits):
    files = {}
    for rel, old, new in edits:
        text = files.get(rel, baseline[rel])
        if text.count(old) != 1:
            raise SystemExit("edit anchor in {} occurs {} times: {!r}".format(rel, text.count(old), old[:60]))
        files[rel] = text.replace(old, new)
    for rel, text in baseline.items():
        with open(os.path.join(ws, rel), "w") as fh:
            fh.write(files.get(rel, text))


def du_mib(path):
    total = 0
    for dirpath, _, filenames in os.walk(path):
        for f in filenames:
            try:
                total += os.lstat(os.path.join(dirpath, f)).st_size
            except OSError:
                pass
    return round(total / 2 ** 20, 1)


def fetch(pin, dl):
    url, sha = pin
    name = os.path.basename(url)
    path = os.path.join(dl, name)
    source = "scratch"
    if not os.path.exists(path):
        for cache in DL_CACHES:
            cand = os.path.join(cache, name)
            if os.path.exists(cand):
                shutil.copyfile(cand, path)
                source = "local_cache"
                break
        else:
            urllib.request.urlretrieve(url, path)
            source = "network"
    with open(path, "rb") as fh:
        digest = hashlib.sha256(fh.read()).hexdigest()
    if digest != sha:
        raise SystemExit("{}: sha256 {} != pinned {}".format(name, digest, sha))
    dest = os.path.join(dl, name + ".d")
    if not os.path.isdir(dest):
        with zipfile.ZipFile(path) as archive:
            archive.extractall(dest)
    return dest, source


def sanitize(text):
    for raw, tag in ((ROOT, "<repo>"), (os.path.expanduser("~"), "<home>")):
        text = text.replace(raw, tag)
    return re.sub(r"/nix/store/[a-z0-9]{32}-", "/nix/store/<hash>-", text)


def anneal_test(anneal, ws, target, env):
    start = time.monotonic()
    proc = subprocess.run([anneal, "--workspace-root", ws, "test", "--json", target],
                          capture_output=True, text=True, env=env)
    wall = int((time.monotonic() - start) * 1000)
    try:
        data = json.loads(proc.stdout)
    except ValueError:
        return {"exit": proc.returncode, "wall_ms": wall, "error": sanitize(proc.stderr.strip())[-400:]}
    test = next((a for a in data["actions"] if a["action"].startswith("command_test")), None)
    status = None
    if test and test.get("message"):
        m = re.search(r"# compat \w+: (\w+) ", test["message"])
        status = m.group(1) if m else None
    return {
        "exit": proc.returncode,
        "wall_ms": wall,
        "test_code": test and test["code"],
        "test_cache": test and test["cache"],
        "test_exit": test and test["test_exit"],
        "status": status,
        "codes": sorted({d["code"] for d in (test or {}).get("diagnostics", [])}),
        "failed_cases": len((test or {}).get("failed_cases") or []),
        "actions": {a["action"]: a["cache"] if a["code"] == "ok" else a["code"] for a in data["actions"]},
        "summary": data.get("summary"),
    }


NATIVE = {
    "//openapi:compat": ["openapi", "--previous", "openapi/released/v1/openapi.json", "--current", "{spec}",
                         "--probes", "openapi/probes/exchanges.json", "--previous-app", "openapi/released/v1/service.py",
                         "--current-app", "openapi/service.py"],
    "//openapi:v0_retired": ["openapi", "--previous", "openapi/released/v0/openapi.json", "--current", "{spec}",
                             "--expect", "openapi.operation_removed@GET /items/{item_id}/history"],
    "//jsonschema:compat": ["jsonschema", "--previous", "jsonschema/released/v1.schema.json", "--current",
                            "jsonschema/order_created.schema.json", "--previous-samples", "jsonschema/samples/v1"],
    "//cli:compat": ["cli", "--previous", "cli/released/v1/inv.py", "--current", "cli/inv.py", "--cases", "cli/cases.json",
                     "--interpreter", "python3 -I"],
    "//protobuf:compat": ["protobuf", "--previous", "{prev_fds}", "--current", "{cur_fds}", "--pylib", "{pylib}"],
}


def native_oracle(ws, scratch, protoc, pylib):
    """Same engine and inputs without Anneal: generated spec and descriptors built directly."""
    nat = os.path.join(scratch, "native")
    shutil.rmtree(nat, ignore_errors=True)
    os.makedirs(nat)
    spec = os.path.join(nat, "openapi.json")
    with open(spec, "w") as fh:
        subprocess.run([sys.executable, "-I", "openapi/service.py"], cwd=ws, stdout=fh, check=True)
    fds = {}
    for name, inc, src in (("prev_fds", "protobuf/released/v1", "orders.proto"), ("cur_fds", "protobuf", "orders.proto")):
        fds[name] = os.path.join(nat, name + ".binpb")
        subprocess.run([protoc, "-I", os.path.join(ws, inc), "--include_imports",
                        "--descriptor_set_out=" + fds[name], src], check=True)
    out = {}
    for target, argv in NATIVE.items():
        argv = [a.format(spec=spec, pylib=pylib, **fds) if "{" in a and "item_id" not in a else a for a in argv]
        proc = subprocess.run([sys.executable, "-I", os.path.join(ws, "compat", "compat.py")] + argv,
                              cwd=ws, capture_output=True, text=True)
        out[target] = proc.returncode
    shutil.rmtree(nat, ignore_errors=True)
    return out


def check(expect, got):
    if expect["result"] == "pass":
        return got.get("exit") == 0 and got.get("test_exit") in (0, None) and got.get("test_code") == "ok"
    if got.get("exit") == 0 or got.get("test_code") != "test_failed":
        return False
    if expect.get("status") and got.get("status") != expect["status"]:
        return False
    return expect["codes"] <= set(got.get("codes") or [])


def matches_native(result, native_exit):
    # The outer Anneal CLI returns 1 both for an incompatible API (1) and
    # unsupported input (2). Compare the inner test process, including 2.
    return native_exit in (0, 1, 2) and result.get("test_exit") == native_exit


def run(argv=None):
    ap = argparse.ArgumentParser()
    ap.add_argument("--anneal", default=os.path.join(ROOT, "target", "debug", "anneal"))
    ap.add_argument("--out", default=os.path.join(ROOT, "docs", "benchmarks", "next-compatibility.jsonl"))
    ap.add_argument("--keep", action="store_true", help="keep the scratch workspace")
    a = ap.parse_args(argv)
    if "ANNEAL_TOOLCHAIN_MANIFEST" not in os.environ:
        raise SystemExit("run inside `nix develop` so Anneal resolves the python toolchain")
    host = (platform.system(), platform.machine())
    if host not in COMPILERS:
        raise SystemExit("no pinned protoc for {}".format(host))
    os.makedirs(SCRATCH, exist_ok=True)
    scratch = tempfile.mkdtemp(prefix="replay-", dir=SCRATCH)
    try:
        return replay(a, host, scratch)
    finally:
        if a.keep:
            print("Retained " + scratch)
        else:
            shutil.rmtree(scratch)


def replay(a, host, scratch):
    dl = os.path.join(scratch, "dl")
    os.makedirs(dl, exist_ok=True)
    pylib, pylib_source = fetch(PYLIB_PIN, dl)
    protoc_dir, protoc_source = fetch(COMPILERS[host], dl)
    protoc = os.path.join(protoc_dir, "bin", "protoc")
    os.chmod(protoc, 0o755)
    records = []
    py_version = subprocess.run([sys.executable, "--version"], capture_output=True, text=True).stdout.strip()

    # Offline engine tests on the toolchain interpreter, with the pinned runtime.
    start = time.monotonic()
    proc = subprocess.run([sys.executable, "-I", os.path.join(KIT, "tests", "test_compat.py")],
                          capture_output=True, text=True, env=dict(os.environ, COMPAT_PYLIB=pylib))
    m = re.search(r"Ran (\d+) tests", proc.stderr)
    records.append({"kind": "offline_tests", "python": py_version, "exit": proc.returncode,
                    "tests": int(m.group(1)) if m else None, "skipped": proc.stderr.count("skipped"),
                    "wall_ms": int((time.monotonic() - start) * 1000), "pins": {"pylib": pylib_source, "protoc": protoc_source}})
    print("offline tests: exit {} ({} tests)".format(proc.returncode, records[-1]["tests"]))
    if proc.returncode:
        print(proc.stderr[-3000:])

    ws = os.path.join(scratch, "ws")
    shutil.copytree(EXAMPLE, ws, ignore=shutil.ignore_patterns(".anneal", "__pycache__"))
    os.makedirs(os.path.join(ws, "compat"))
    for f in ("BUILD", "compat.bzl", "compat.py"):
        shutil.copy(os.path.join(KIT, f), os.path.join(ws, "compat", f))
    build = os.path.join(ws, "tools", "BUILD")
    with open(build) as fh:
        text = fh.read()
    for old, new in zip(PROTOC_MAC_ARM, COMPILERS[host]):
        text = text.replace(old, new)
    with open(build, "w") as fh:
        fh.write(text)
    edited = sorted({rel for _, edits, _ in SCENARIOS for rel, _, _ in edits})
    baseline = {}
    for rel in edited:
        with open(os.path.join(ws, rel)) as fh:
            baseline[rel] = fh.read()
    env = dict(os.environ, ANNEAL_STORE_DIR="local")
    peak = 0.0
    failures = 0
    try:
        for name, edits, expected in SCENARIOS:
            apply_edits(ws, baseline, edits)
            results = {}
            for target in TARGETS:
                results[target] = anneal_test(a.anneal, ws, target, env)
            native = native_oracle(ws, scratch, protoc, pylib)
            size = du_mib(scratch)
            peak = max(peak, size)
            for target in TARGETS:
                got = results[target]
                ok = check(expected[target], got)
                agrees = matches_native(got, native[target])
                failures += 0 if ok and agrees else 1
                exp = dict(expected[target])
                if "codes" in exp:
                    exp["codes"] = sorted(exp["codes"])
                records.append({"kind": "scenario", "scenario": name, "target": target, "expected": exp,
                                "ok": ok, "native_exit": native[target], "native_agrees": agrees, **got})
                print("{:13} {:22} {:4} exit={} status={} cache={} codes={} native={}".format(
                    name, target, "ok" if ok and agrees else "FAIL", got.get("exit"), got.get("status"),
                    got.get("test_cache"), ",".join(got.get("codes") or []), native[target]))
            if size > CAP_MIB:
                raise SystemExit("scratch {} MiB exceeds the {} MiB cap".format(size, CAP_MIB))
    finally:
        records.append({"kind": "summary", "host": "{}-{}".format(*host), "scenarios": len(SCENARIOS),
                        "targets": len(TARGETS), "mismatches": failures, "peak_scratch_mib": peak,
                        "scratch_cap_mib": CAP_MIB, "anneal": os.path.relpath(a.anneal, ROOT)})
        with open(a.out, "w") as fh:
            for r in records:
                fh.write(sanitize(json.dumps(r, sort_keys=True)) + "\n")
    print("mismatches: {}; peak scratch {} MiB".format(failures, peak))
    return 1 if failures or records[0]["exit"] else 0


if __name__ == "__main__":
    sys.exit(run())
