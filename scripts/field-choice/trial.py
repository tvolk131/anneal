"""Prepare isolated developer tasks and check the resulting changes independently."""
import argparse
import json
import os
from pathlib import Path
import shlex
import shutil
import subprocess
import tempfile

SOURCE = Path(__file__).resolve().parents[2] / "examples/api-client"
README = """# Catalog client

The Python Item model exports a JSON schema. A Node generator turns the schema
into the web decoder. The generated files are disposable.

From the repository root, exercise the full chain without installing packages.

```sh
(cd api && python3 schema.py)
cp api/item.json codegen/
(cd codegen && node generate.mjs)
mkdir -p web/client
cp codegen/client/item.mjs web/client/
(cd web && npm test)
```
"""
HINT = """
You can also run `anneal verify --full` to regenerate and test in isolation.
"""
TASKS = {"stock": ("in_stock", True, 1), "rating": ("rating", 2, "2")}


def prepare(root, binary, hint, native_only=False):
    root.mkdir(parents=True, exist_ok=False)
    repo = root / "catalog"
    shutil.copytree(SOURCE, repo, ignore=shutil.ignore_patterns(
        ".anneal", ".venv", "node_modules", "__pycache__", "client", "item.json"))
    if native_only:
        for config in [repo / "anneal.toml", *repo.glob("*/BUILD.anneal")]:
            config.unlink()
    (repo / "README.md").write_text(README + (HINT if hint else ""))
    with (repo / ".gitignore").open("a") as ignore:
        ignore.write("\n/api/item.json\n/codegen/item.json\n/codegen/client/\n")
    for command in (["init", "-q"], ["add", "."], ["-c", "user.name=Example",
            "-c", "user.email=example@example.invalid", "-c", "commit.gpgsign=false",
            "commit", "-qm", "Catalog"]):
        subprocess.run(["git", *command], cwd=repo, check=True)
    # Record tool name and subcommand only. Never log the environment or arbitrary arguments.
    tools = root / "tools"
    tools.mkdir()
    for name in ("node", "npm", "python3", "anneal"):
        exe = binary if name == "anneal" else shutil.which(name)
        wrapper = tools / name
        wrapper.write_text(f"""#!{shutil.which("sh")}
case "$1" in
  verify|test|setup|schema.py|generate.mjs|audit|plan|--test) action="$1";;
  *) action=other;;
esac
printf '%s %s\\n' {name} "$action" >> {shlex.quote(str(root / 'trace'))}
exec {shlex.quote(str(exe))} "$@"
""")
        wrapper.chmod(0o755)
    (root / "env.sh").write_text(
        f'export PATH={shlex.quote(str(tools))}:{shlex.quote(os.environ["PATH"])}\n'
        f'export ANNEAL_TOOLCHAIN_MANIFEST={shlex.quote(os.environ["ANNEAL_TOOLCHAIN_MANIFEST"])}\n'
        'export ANNEAL_STORE_DIR=local npm_config_offline=true\n')


def grade(repo, binary, task):
    field, valid, invalid = TASKS[task]
    item = {"title": "A", "has_description": False, field: valid}
    with tempfile.TemporaryDirectory() as tmp:
        stage = Path(tmp)
        for path in ("api/schema.py", "codegen/generate.mjs"):
            shutil.copyfile(repo / path, stage / Path(path).name)
        for cmd in (["python3", "schema.py"], ["node", "generate.mjs"]):
            subprocess.run(cmd, cwd=stage, check=True, timeout=30)
        script = """
import assert from 'node:assert/strict';
import {decode} from './client/item.mjs';
const [item, field, bad] = JSON.parse(process.argv[1]);
assert.deepEqual(decode(item), item);
for (const [k,v] of [[field, bad], ['title', 1], ['has_description', 'true']]) {
  assert.throws(() => decode({...item, [k]: v}), TypeError);
}
delete item[field];
assert.throws(() => decode(item), TypeError);
"""
        subprocess.run(["node", "--input-type=module", "-e", script,
                        json.dumps([item, field, invalid])], cwd=stage, check=True, timeout=30)
        # Re-run from source without any generated files or warm store.
        clean = stage / "replay"
        shutil.copytree(repo, clean, ignore=shutil.ignore_patterns(
            ".git", ".anneal", ".venv", "node_modules", "__pycache__", "client", "item.json"))
        # Supply the reference graph for the two trials that started without it.
        for config in [SOURCE / "anneal.toml", *SOURCE.glob("*/BUILD.anneal")]:
            dest = clean / config.relative_to(SOURCE)
            if not dest.exists():
                shutil.copyfile(config, dest)
        def verify():
            result = subprocess.run([binary, "--store-dir", "local", "verify", "--full", "--json"],
                                    cwd=clean, capture_output=True, timeout=120)
            report = json.loads(result.stdout)
            return result.returncode, report
        code, report = verify()
        if code != 0 or not report.get("complete") or not report.get("ok"):
            raise ValueError("clean verification failed")
        # A regression test must fail on the previous producer.
        shutil.copyfile(SOURCE / "api/schema.py", clean / "api/schema.py")
        code, mutant = verify()
        if code != 1 or not any(a["code"] == "test_failed" and "//web:app" in a["action"]
                                for a in mutant.get("actions", [])):
            raise ValueError("the web suite did not specifically reject the old schema")
        print(json.dumps({"task": task, "decoder": "pass", "clean": "pass",
                          "old_schema": "rejected", "clean_actions": len(report["actions"]),
                          "cases": sum((a.get("cases") or {}).get("total", 0) for a in report["actions"])}))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("mode", choices=["prepare", "grade"])
    parser.add_argument("root", type=Path)
    parser.add_argument("--anneal", type=Path, required=True)
    variant = parser.add_mutually_exclusive_group()
    variant.add_argument("--hint", action="store_true")
    variant.add_argument("--without-graph", action="store_true")
    parser.add_argument("--task", choices=TASKS)
    args = parser.parse_args()
    if args.mode == "prepare":
        prepare(args.root.resolve(), args.anneal.resolve(strict=True), args.hint, args.without_graph)
    elif args.task:
        grade(args.root.resolve() / "catalog", args.anneal.resolve(strict=True), args.task)
    else:
        parser.error("--task is required for grading")
