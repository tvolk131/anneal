#!/usr/bin/env python3
"""Live Protobuf contract scenarios for examples/contracts-protobuf.

Copies the example into target/contracts/protobuf/ws, applies each schema edit
in order, runs Anneal and an equivalent native protoc + Python check, and
writes sanitized evidence. Run inside `nix develop` from the repository root:

    python3 scripts/contracts-protobuf/run.py [--anneal target/debug/anneal]
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import shutil
import subprocess
import sys
import time
import urllib.request
import zipfile

ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", ".."))
EXAMPLE = os.path.join(ROOT, "examples", "contracts-protobuf")
SCRATCH = os.path.join(ROOT, "target", "contracts", "protobuf")
TARGETS = {"wire": "//python:wire_compat", "rust_v1": "//rust/consumer:consumer"}
PINS = {
    "protoc": ("https://github.com/protocolbuffers/protobuf/releases/download/v34.1/protoc-34.1-osx-aarch_64.zip",
               "2c7e92b8b578916937df132b3032e2e8e6c170862ecf7a8333094a6f3d03650c"),
    "pylib": ("https://files.pythonhosted.org/packages/88/95/608f665226bca68b736b79e457fded9a2a38c4f4379a4a7614303d9db3bc/protobuf-7.34.1-py3-none-any.whl",
              "bb3812cd53aefea2b028ef42bd780f5b96407247f20c6ef7c679807e9d188f11"),
}

# Digests published on the v34.1 GitHub release. Select the exact same
# compiler for the native oracle and the disposable Anneal workspace.
COMPILERS = {
    ("Darwin", "arm64"): PINS["protoc"],
    ("Darwin", "x86_64"): (PINS["protoc"][0].replace("osx-aarch_64", "osx-x86_64"),
        "ab124429c1f49951f03b6c0c0e911fec04e2c7c20de5c935e0cde7353bbd016c"),
    ("Linux", "aarch64"): (PINS["protoc"][0].replace("osx-aarch_64", "linux-aarch_64"),
        "31c5e9e3c7bf013cf41fb97765ee255c140024a6b175b6cc9b64beddd7c23ba7"),
    ("Linux", "x86_64"): (PINS["protoc"][0].replace("osx-aarch_64", "linux-x86_64"),
        "af27ea66cd26938fe48587804ca7d4817457a08350021a1c6e23a27ccc8c6904"),
}


def configure_compiler(build, compiler):
    return apply_edits(build, zip(PINS["protoc"], compiler))


ADDITIVE = [
    ("  Status status = 4;\n", "  Status status = 4;\n  string currency = 5;\n"),
    ("  STATUS_PAID = 2;\n", "  STATUS_PAID = 2;\n  STATUS_REFUNDED = 3;\n"),
    ("  rpc GetOrder(GetOrderRequest) returns (Order);\n",
     "  rpc GetOrder(GetOrderRequest) returns (Order);\n  rpc RefundOrder(GetOrderRequest) returns (Order);\n"),
]
COMMENT = [("message Order {\n", "// An order as stored and served. Amounts are minor units.\nmessage Order {\n")]

# (name, edits applied to the released baseline, expected: wire, rust_v1, new clients agree)
SCENARIOS = [
    ("clean", [], {"wire": True, "rust_v1": True}),
    ("additive_compatible", ADDITIVE, {"wire": True, "rust_v1": True}),
    ("comment_only_cutoff", ADDITIVE + COMMENT, {"wire": True, "rust_v1": True}),
    ("breaking_type_change", ADDITIVE + COMMENT + [("  int64 amount_cents = 2;\n", "  string amount_cents = 2;\n")],
     {"wire": False, "rust_v1": False}),
    ("breaking_field_renumber", ADDITIVE + COMMENT + [("  repeated string skus = 3;\n", "  repeated string skus = 6;\n")],
     {"wire": False, "rust_v1": False}),
    ("repair", ADDITIVE + COMMENT, {"wire": True, "rust_v1": True}),
]

LINE = re.compile(r"^\s*(ok|FAIL|CACHED|skip)\s+(.*)$")


def apply_edits(text, edits):
    for old, new in edits:
        if text.count(old) != 1:
            raise ValueError(f"edit anchor not unique: {old!r}")
        text = text.replace(old, new)
    return text


def current_schema(baseline, edits):
    head = baseline.replace(
        "// Released contract v1. Deployed consumers were generated from this file.\n"
        "// Never edit it; the wire check compares the current schema against it.\n",
        "// Current contract. Producers and new clients are generated from this file.\n"
        "// Changes must stay wire compatible with schema/released/v1/orders.proto.\n")
    return apply_edits(head, edits)


def parse_anneal(output):
    """Map target -> status and collect action status counts from Anneal's output."""
    actions, status = {}, {}
    for line in output.splitlines():
        m = LINE.match(line)
        if not m:
            continue
        state, what = m.groups()
        actions[what.strip()] = state
    for key, label in TARGETS.items():
        rel = [s for a, s in actions.items() if label in a and ("command_test" in a or "test-run" in a)]
        status[key] = None if not rel else ("FAIL" not in rel and "skip" not in rel)
    return actions, status


def sanitize(text):
    for raw, tag in ((ROOT, "<repo>"), (os.path.expanduser("~"), "<home>")):
        text = text.replace(raw, tag)
    return re.sub(r"/nix/store/[a-z0-9]{32}-", "/nix/store/<hash>-", text)


def fetch_pins(compiler):
    dl = os.path.join(SCRATCH, "dl")
    os.makedirs(dl, exist_ok=True)
    out = {}
    for name, (url, sha) in dict(PINS, protoc=compiler).items():
        path = os.path.join(dl, os.path.basename(url))
        if not os.path.exists(path):
            urllib.request.urlretrieve(url, path)
        digest = hashlib.sha256(Path(path).read_bytes()).hexdigest()
        if digest != sha:
            raise SystemExit(f"{name}: sha256 {digest} != pinned {sha}")
        dest = os.path.join(dl, name)
        if not os.path.isdir(dest):
            with zipfile.ZipFile(path) as archive:
                archive.extractall(dest)
        out[name] = dest
    protoc = os.path.join(out["protoc"], "bin", "protoc")
    os.chmod(protoc, 0o755)
    return protoc, out["pylib"]


def native_check(ws, protoc, pylib):
    """Same compile and wire check without Anneal, using host python3."""
    nat = os.path.join(SCRATCH, "native")
    shutil.rmtree(nat, ignore_errors=True)
    for name, inc in (("current", "schema"), ("released", "schema/released/v1")):
        gen = os.path.join(nat, name, "py_" + name)
        os.makedirs(gen)
        subprocess.run([protoc, "-I", os.path.join(ws, inc),
                        f"--descriptor_set_out={os.path.join(nat, name, name + '.binpb')}",
                        f"--python_out={gen}", "orders.proto"], check=True)
    proc = subprocess.run([sys.executable, "-I", os.path.join(ws, "python", "wire.py"), "check",
                           "--pylib", pylib, "--root", nat], capture_output=True, text=True)
    report = json.loads(proc.stdout)
    digests = {n: hashlib.sha256(Path(nat, n, n + ".binpb").read_bytes()).hexdigest()
               for n in ("current", "released")}
    return proc.returncode == 0, report, digests


def run(argv=None):
    ap = argparse.ArgumentParser()
    ap.add_argument("--anneal", default=os.path.join(ROOT, "target", "debug", "anneal"))
    ap.add_argument("--out", default=os.path.join(ROOT, "docs", "benchmarks", "contracts-protobuf.jsonl"))
    ap.add_argument("--keep", action="store_true", help="keep the scratch workspace")
    a = ap.parse_args(argv)
    if "ANNEAL_TOOLCHAIN_MANIFEST" not in os.environ:
        raise SystemExit("run inside `nix develop` so Anneal resolves the python and rust toolchains")
    host = (platform.system(), platform.machine())
    if host not in COMPILERS:
        raise SystemExit(f"No pinned protoc for {host}")
    compiler = COMPILERS[host]
    protoc, pylib = fetch_pins(compiler)
    ws = os.path.join(SCRATCH, "ws")
    shutil.rmtree(ws, ignore_errors=True)
    shutil.copytree(EXAMPLE, ws, ignore=shutil.ignore_patterns(".anneal", "target", "generated"))
    build_path = os.path.join(ws, "tools", "BUILD")
    with open(build_path) as fh:
        build = configure_compiler(fh.read(), compiler)
    with open(build_path, "w") as fh:
        fh.write(build)
    # A per-run comment gives fresh action keys without changing any descriptor,
    # so a warm shared store cannot hide whether an edit re-ran or cut off.
    nonce = f"// run {os.urandom(6).hex()}\n"
    rel_path = os.path.join(ws, "schema", "released", "v1", "orders.proto")
    baseline = Path(rel_path).read_text()
    with open(rel_path, "a") as fh:
        fh.write(nonce)
    with open(os.path.join(ws, "python", "wire.py"), "a") as fh:
        fh.write("#" + nonce[2:])
    records = []
    try:
        for name, edits, expected in SCENARIOS:
            with open(os.path.join(ws, "schema", "orders.proto"), "w") as fh:
                fh.write(current_schema(baseline, edits) + nonce)
            start = time.monotonic()
            out, exits, per_run = "", [], {}
            for key, target in TARGETS.items():  # `anneal test` takes one target
                proc = subprocess.run([a.anneal, "--workspace-root", ws, "--jobs", "4", "test", target],
                                      capture_output=True, text=True)
                out += proc.stdout + proc.stderr
                exits.append(proc.returncode)
                per_run[key] = parse_anneal(proc.stdout + proc.stderr)[0]
            wall = round(time.monotonic() - start, 2)
            _, status = parse_anneal(out)
            native_ok, report, digests = native_check(ws, protoc, pylib)
            # States from the first run that touches each action (later runs see it cached).
            downstream = {k: per_run[run].get(k) for run, k in (
                ("wire", "genrule //schema:current"), ("wire", "command_test //python:wire_compat"),
                ("rust_v1", "genrule //python:sample"), ("rust_v1", "genrule //schema:released_rust"),
                ("rust_v1", "cargo_workspace test-run //rust/consumer:consumer orders-v1-consumer unit"))}
            rec = {
                "scenario": name,
                "anneal_exits": exits,
                "anneal": status,
                "expected": expected,
                "matches_expected": (status == expected and all(
                    code == (0 if expected[key] else 1) for key, code in zip(TARGETS, exits)
                )),
                "native_wire_compatible": native_ok,
                "native_parity": native_ok == status["wire"],
                "new_clients_agree": report["new_clients_agree"],
                "descriptor_breaks": report["descriptor_breaks"],
                "additions": report["additions"],
                "old_consumer_runtime": report["runtime"]["new_producer->old_consumer"],
                "current_descriptor_sha256": digests["current"],
                "action_states": downstream,
                "wall_seconds": wall,
                "summaries": [sanitize(l) for l in out.splitlines() if l.startswith("tests:")],
                "protoc_sha256": compiler[1],
                "host": f"{platform.system()}-{platform.machine()}",
            }
            if not rec["matches_expected"]:
                print(sanitize(out[-2000:]), file=sys.stderr)
            records.append(rec)
            print(json.dumps({k: rec[k] for k in ("scenario", "anneal", "matches_expected", "native_parity",
                                                     "new_clients_agree", "wall_seconds")}), flush=True)
    finally:
        if not a.keep:
            shutil.rmtree(ws, ignore_errors=True)
            shutil.rmtree(os.path.join(SCRATCH, "native"), ignore_errors=True)
    with open(a.out, "w") as fh:
        for rec in records:
            fh.write(json.dumps(rec, sort_keys=True) + "\n")
    cutoff = records[2]["action_states"]
    ok = (all(r["matches_expected"] and r["native_parity"] and r["new_clients_agree"] for r in records)
          and records[1]["current_descriptor_sha256"] == records[2]["current_descriptor_sha256"]
          and all(state == ("ok" if action == "genrule //schema:current" else "CACHED")
                  for action, state in cutoff.items()))
    print(f"{'PASS' if ok else 'FAIL'}: {sum(r['matches_expected'] for r in records)}/{len(records)} scenarios as expected")
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(run())
