"""Compare a warm workspace build script against fresh Cargo, including omitted reads."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import statistics
import subprocess
import tempfile
import time

SCRIPT = """fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let value = std::fs::read_to_string("schema.txt").unwrap();
    println!("cargo:rustc-env=VALUE={value}");
}
"""
LIB = """#[test]
fn current() {
    assert_eq!(env!("VALUE"), include_str!("../schema.txt"));
}
"""
STEPS = (("cold", "old", 0), ("leaf", "old", 1),
         ("schema", "new", 1), ("schema_again", "end", 1))


def trial(binary, root):
    root.mkdir()
    (root / "src").mkdir()
    (root / "BUILD").write_text("cargo_workspace(name='ws')\n")
    (root / "Cargo.toml").write_text("[package]\nname='gen'\nversion='0.1.0'\nedition='2021'\n")
    (root / "Cargo.lock").write_text("version=4\n[[package]]\nname='gen'\nversion='0.1.0'\n")
    (root / "build.rs").write_text(SCRIPT)
    env = dict(os.environ, ANNEAL_STORE_DIR="local", XDG_CONFIG_HOME=str(root.parent / "config"))
    for key in ("ANNEAL_RUSTC_WRAPPER", "ANNEAL_REMOTE_CACHE", "ANNEAL_MACHINE_JOBS"):
        env.pop(key, None)
    rows = {}
    for step, schema, revision in STEPS:
        (root / "src/lib.rs").write_text(LIB + f"// revision {revision}\n")
        (root / "schema.txt").write_text(schema)
        if binary:
            cmd = [binary, "--exec-mode", "incremental", "test", "//:ws", "--json"]
        else:
            cmd = ["cargo", "test", "--offline", "--locked", "--lib"]
            env.update(CARGO_TARGET_DIR=str(root.parent / step), CARGO_INCREMENTAL="0")
        start = time.monotonic()
        result = subprocess.run(cmd, cwd=root, capture_output=True, text=True, env=env)
        elapsed = round(1000 * (time.monotonic() - start), 2)
        if binary:
            report = json.loads(result.stdout)
            tests = [a for a in report["actions"] if "test-run " in a["action"]]
            if len(tests) != 1 or tests[0]["cases"]["total"] != 1:
                raise RuntimeError("expected exactly one unit test")
            if result.returncode and not (
                result.returncode == 1 and tests[0]["code"] == "test_failed"
                and 'left: "old"' in tests[0]["message"] and f'right: "{schema}"' in tests[0]["message"]
            ):
                raise RuntimeError(f"unexpected failure at {step}")
        elif result.returncode or "1 passed" not in result.stdout:
            raise RuntimeError(f"clean Cargo disagreed at {step}")
        rows[step] = {"wall_ms": elapsed, "passed": result.returncode == 0}
    return rows


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--baseline", type=Path, required=True)
    parser.add_argument("--candidate", type=Path, required=True)
    parser.add_argument("--trials", type=int, default=4)
    parser.add_argument("--out", type=Path, required=True)
    args = parser.parse_args()
    if args.trials < 1:
        parser.error("expected a positive trial count")
    arms = {"baseline": args.baseline.resolve(), "candidate": args.candidate.resolve()}
    records = {"sha256": {name: {p.name: hashlib.sha256(p.read_bytes()).hexdigest()
                                 for p in (binary, binary.with_name("anneal-rustc-wrapper"))}
                          for name, binary in arms.items()}, "load_start": os.getloadavg()[0]}
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        records["clean_cargo"] = trial(None, root / "native")
        records["trials"] = rows = []
        for i in range(args.trials):
            pair = {}
            for name in (list(arms) if i % 2 == 0 else list(reversed(arms))):
                pair[name] = trial(arms[name], root / f"{name}-{i}")
            rows.append(pair)
    records["load_end"] = os.getloadavg()[0]
    args.out.write_text(json.dumps(records, indent=2) + "\n")
    for step, _, _ in STEPS:
        for name in arms:
            print(step, name, statistics.median(p[name][step]["wall_ms"] for p in rows),
                  "ms,", sum(p[name][step]["passed"] for p in rows), "passed")
    return int(any(not result["passed"] for pair in rows for result in pair["candidate"].values()))


if __name__ == "__main__":
    raise SystemExit(main())
