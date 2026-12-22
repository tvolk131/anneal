"""Check real example graphs with the CLI, offline, before any build or fetch."""

import argparse
import json
from pathlib import Path
import shutil
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[2]
# One representative edit and independently expected consumer checks per workspace.
# The FastAPI overlay names paths that exist only after fetching the pinned repository.
CASES = {
    "openapi": ("backend/app/models.py", ["check //frontend:app"]),
    "database": ("db/migrations/0002_invoice_status.sql",
                 ["test //:app_fresh", "test //:app_upgrade", "test //:upgrade_contract"]),
    "tauri": ("src-tauri/src/contract.rs", ["test //src-tauri:backend", "check //web:web", "test //web:web"]),
    "protobuf": ("schema/orders.proto", ["test //python:wire_compat", "test //rust/consumer:consumer"]),
    "wasm": ("rust/src/lib.rs", ["check //web:typecheck", "test //web:runtime_test"]),
    "native": ("stage_extension.py", ["test //py:contract_test"]),
    "graphql": ("schema/src/schema.graphql", ["test //web:app", "test //admin:app"]),
    "deploy": ("deploy/values.yaml", ["test //:env_contract", "test //:port_contract", "test //:asset_contract"]),
    "mobile": ("core/src/lib.rs", ["test //abi:abi", "test //ios:ios", "test //android:android"]),
}


def check(binary, name, work):
    source, expected = CASES[name]
    example = ROOT / "examples" / f"contracts-{name}"
    if name == "openapi":
        example /= "overlay"
    shutil.copytree(example, work, ignore=shutil.ignore_patterns(
        ".git", ".anneal", "node_modules", "target", "__pycache__", ".venv"))
    path = work / source
    if name == "openapi" and not path.exists():
        path.touch()

    def query(*args):
        result = subprocess.run([binary, *args, "--json"], cwd=work, text=True,
                                capture_output=True, timeout=45)
        if result.returncode:
            raise RuntimeError(f"{name}: {args} failed: {result.stdout} {result.stderr}")
        return json.loads(result.stdout)

    impact = query("impact", source)
    if not impact["configured"] or impact["workspace_wide"] or impact["path"] != source:
        raise ValueError(f"{name}: expected a package for {source}")
    affected = {row["target"]: row for row in impact["affected"]}
    for check in expected:
        kind, target = check.split()
        row = affected[target]
        if kind not in row["supports"] or row["chain"][-1] != target:
            raise ValueError(f"{name}: missing consumer {check}")
    # Confirm reverse lookup of explicit destinations, including disjoint consumers
    # of a single generated file. Discovery must work with absent editor copies.
    seen = {}
    for route in impact["downstream_routes"]:
        dest = route["path"]
        if dest not in seen:
            seen[dest] = query("impact", dest)["generated_inputs"]
        if route not in seen[dest]:
            raise ValueError(f"{name}: lost producer for {dest}")
    if (work / ".anneal").exists():
        raise ValueError(f"{name}: discovery wrote workspace state")

    for args in (["init", "-q"], ["add", "."], ["-c", "user.name=Test",
                 "-c", "user.email=test@example.invalid", "-c", "commit.gpgsign=false",
                 "commit", "-qm", "baseline"]):
        subprocess.run(["git", *args], cwd=work, check=True, timeout=30)
    with path.open("ab") as stream:
        stream.write(b"\n")
    plan = query("plan")
    if (plan["changed_files"] != [source] or sorted(affected) != sorted(plan["targets"])
            or impact["required"] != plan.get("required", [])):
        raise ValueError(f"{name}: hypothetical impact disagrees with the single-edit plan")
    print(f"{name}: {source} -> {', '.join(expected)}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--anneal", type=Path, default=ROOT / "target/debug/anneal")
    parser.add_argument("--only", choices=CASES)
    args = parser.parse_args()
    for name in [args.only] if args.only else CASES:
        with tempfile.TemporaryDirectory() as tmp:
            check(args.anneal.resolve(), name, Path(tmp) / "checkout")


if __name__ == "__main__":
    main()
